use std::collections::{HashMap, HashSet};

use celeste_client::{
    CompactionId, CompactionOutcome, CompactionRecord, HistoryItem, ServerExtension, ServerHistory,
    ServerItem, StatusId, StatusRecord, StatusReport,
};
use celeste_core::{Message, Part, Role, ToolResult, ToolStatus, Usage};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Stylize},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    markdown,
    theme::{accent, dim, ink, lavender, mint, peach, pink, rose, secondary},
};

pub fn clean(text: &str) -> String {
    text.chars().map(clean_char).collect()
}

pub fn clean_char(ch: char) -> char {
    match ch {
        '\n' | '\r' | '\t' => ' ',
        '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => '�',
        ch if ch.is_control() => '�',
        ch => ch,
    }
}

pub fn clip(text: &str, width: usize) -> String {
    let text = clean(text);
    if text.width() <= width {
        return text;
    }
    let mut left = width;
    let mut out = String::new();
    for g in text.graphemes(true) {
        if g.width() >= left {
            break;
        }
        out.push_str(g);
        left -= g.width();
    }
    if width > 0 {
        out.push('…');
    }
    out
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![];
    wrap_plain(text, width, |row, _| lines.push(row.to_owned()));
    lines
}

fn wrap_plain(text: &str, width: usize, mut emit: impl FnMut(&str, bool)) {
    for raw in text.split('\n') {
        let text = clean(&raw.replace('\t', "    "));
        let mut continuation = false;
        wrap_line(&text, width, |row| {
            emit(row, continuation);
            continuation = true;
        });
    }
}

pub fn wrap_line(text: &str, width: usize, mut emit: impl FnMut(&str)) {
    let width = width.max(1);
    let mut start = 0;
    let mut used = 0;
    let mut append = |offset, len| {
        if used > 0 && used + len > width {
            emit(&text[start..offset]);
            start = offset;
            used = 0;
        }
        used += len;
    };
    for (offset, word) in text.split_word_bound_indices() {
        let len = word.width();
        if len <= width {
            append(offset, len);
        } else {
            for (index, grapheme) in word.grapheme_indices(true) {
                append(offset + index, grapheme.width());
            }
        }
    }
    emit(&text[start..]);
}

enum Entry {
    Speaker(&'static str),
    Subagent(WorkerReport),
    Text(Role, String),
    MessageEnd,
    Reasoning(ReasoningRow),
    Tool(ToolRow),
    Compaction(CompactionRow),
    Status(StatusRow),
}

#[derive(Default)]
struct ReasoningRow {
    text: String,
    expanded: bool,
    done: bool,
    top: usize,
    max_top: usize,
}

fn computing_header(done: bool) -> Line<'static> {
    let (symbol, color) = if done {
        ("✦", mint())
    } else {
        ("☾", lavender())
    };
    Line::from(vec![symbol.fg(color), " computing".fg(lavender())])
}

impl ReasoningRow {
    fn render(&mut self, lines: &mut Vec<Line<'static>>, width: usize, height: usize) {
        let text = self.text.trim_matches(['\r', '\n']);
        if text.trim().is_empty() {
            return;
        }
        let mut header = computing_header(self.done);
        header.push_span(if self.expanded { " ▾" } else { " ▸" }.fg(dim()));
        if !self.expanded {
            lines.push(header);
            return;
        }
        let rows = wrap(text, width.saturating_sub(4));
        self.max_top = rows.len().saturating_sub(height);
        self.top = self.top.min(self.max_top);
        if self.max_top > 0 {
            header.push_span(format!(
                " · {}–{}/{}",
                self.top + 1,
                self.top + height,
                rows.len()
            ));
        }
        lines.push(header);
        for row in rows.into_iter().skip(self.top).take(height) {
            lines.push(Line::from(vec!["  │ ".fg(dim()), row.fg(dim())]));
        }
    }
}

struct ToolRow {
    name: String,
    arguments: Option<serde_json::Value>,
    result: Option<Box<ToolResult>>,
    expanded: bool,
    reviewing: bool,
}

impl ToolRow {
    fn expandable(&self) -> bool {
        !matches!(self.name.as_str(), "close_worker" | "close_agent")
    }

    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        // Keep coordination calls in history so a later failure can appear in place.
        if matches!(
            self.name.as_str(),
            "list_agents"
                | "list_workers"
                | "inspect_agent"
                | "inspect_worker"
                | "wait_agent"
                | "wait_worker"
        ) && !self.failed()
        {
            return;
        }
        let (symbol, color) = self.state();
        let action = match self.name.as_str() {
            "spawn_agent" | "spawn_worker" => Some("delegate"),
            "send_agent" | "send_worker" => Some("follow_up"),
            "wait_agent" | "wait_worker" => Some("wait_for"),
            "close_agent" | "close_worker" => Some("close"),
            "list_agents" | "list_workers" => Some("workers"),
            "inspect_agent" | "inspect_worker" => Some("inspect"),
            _ => None,
        };
        let preview = self.preview();
        lines.push(status_header(
            symbol,
            color,
            action.unwrap_or(&self.name),
            preview.as_deref(),
            width,
        ));
        if !self.expanded {
            return;
        }
        if action.is_some() {
            // Show the full task below the header only when the preview was clipped.
            if let Some(text) = preview.as_deref()
                && lines
                    .last()
                    .is_some_and(|line| !line.to_string().ends_with(text))
            {
                lines.extend(
                    wrap(text, width)
                        .into_iter()
                        .map(|line| Line::from(line.fg(dim()))),
                );
            }
            if let Some(result) = &self.result {
                let color = if self.failed() { rose() } else { ink() };
                lines.extend(
                    wrap(result.text(), width)
                        .into_iter()
                        .map(|line| Line::from(line.fg(color))),
                );
            }
            return;
        }
        if let Some(arguments) = &self.arguments {
            let text = match arguments {
                serde_json::Value::String(raw) => raw.clone(),
                _ => format!("{arguments:#}"),
            };
            tool_detail(lines, &text, width, dim());
        }
        if let Some(result) = &self.result {
            let text = result.text().trim_matches(['\r', '\n']);
            if !text.is_empty() {
                tool_detail(
                    lines,
                    text,
                    width,
                    if color == rose() { rose() } else { ink() },
                );
            }
        }
    }

    fn failed(&self) -> bool {
        self.result.as_ref().is_some_and(|result| {
            !matches!(result.status, ToolStatus::Ok)
                || result.output.exit_code.is_some_and(|code| code != 0)
        })
    }

    fn state(&self) -> (&'static str, Color) {
        if self.failed() {
            ("✕", rose())
        } else if self.result.is_some() {
            ("✦", mint())
        } else if self.reviewing {
            ("◇", accent())
        } else {
            ("✧", lavender())
        }
    }

    /// A one-line hint of what the call is about: the file, command, or other
    /// target from its arguments, falling back to what a result says it wrote
    /// when a replayed transcript has no matching call.
    fn preview(&self) -> Option<String> {
        if let Some(arguments) = &self.arguments
            && let Some(preview) = argument_preview(&self.name, arguments)
        {
            if matches!(self.name.as_str(), "spawn_agent" | "spawn_worker")
                && let Some(id) = self
                    .result
                    .as_ref()
                    .and_then(|r| r.output.annotation.as_ref())
            {
                return Some(format!("{id} · {preview}"));
            }
            return Some(preview);
        }
        let result = self.result.as_deref()?;
        if let Some(path) = result.output.written.first() {
            return one_line(&path.display().to_string());
        }
        result.output.annotation.as_deref().and_then(one_line)
    }
}

fn status_header(
    symbol: &str,
    color: Color,
    name: &str,
    preview: Option<&str>,
    width: usize,
) -> Line<'static> {
    // Keep the status symbol visible at any width: spend what is left after
    // the symbol on the name, then on as much preview as fits.
    let available = width.saturating_sub(symbol.width() + 1);
    let name = clip(name, available);
    let name_width = name.width();
    let room = available.saturating_sub(name_width + 1);
    let preview = preview.filter(|_| room >= 4);
    let mut spans = vec![
        symbol.to_owned().fg(color),
        " ".fg(dim()),
        name.fg(peach()).bold(),
    ];
    if let Some(preview) = preview {
        spans.push(Span::raw(" "));
        spans.push(clip(preview, room).fg(secondary()));
    }
    Line::from(spans)
}

struct CompactionRow {
    id: CompactionId,
    automatic: bool,
    instructions: Option<String>,
    outcome: Option<CompactionOutcome>,
    expanded: bool,
}

impl CompactionRow {
    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        let (symbol, color) = match &self.outcome {
            None => ("✧", lavender()),
            Some(CompactionOutcome::Completed { .. }) => ("✦", mint()),
            Some(CompactionOutcome::Failed { .. } | CompactionOutcome::Cancelled) => ("✕", rose()),
        };
        let preview = match &self.outcome {
            Some(CompactionOutcome::Completed {
                covered_messages,
                estimated_tokens,
                ..
            }) => {
                let covered = match covered_messages {
                    1 => "1 message".to_owned(),
                    n => format!("{n} messages"),
                };
                let mut text = format!("{covered} · ~{estimated_tokens} tokens");
                if self.automatic {
                    text.push_str(" · automatic");
                }
                Some(text)
            }
            Some(CompactionOutcome::Failed { error }) => one_line(error),
            Some(CompactionOutcome::Cancelled) => Some("cancelled".into()),
            None => self
                .instructions
                .as_deref()
                .and_then(one_line)
                .or_else(|| self.automatic.then(|| "automatic".into())),
        };
        lines.push(status_header(
            symbol,
            color,
            "compact",
            preview.as_deref(),
            width,
        ));
        if !self.expanded {
            return;
        }
        if let Some(instructions) = &self.instructions {
            tool_detail(lines, instructions, width, dim());
        }
        match &self.outcome {
            Some(CompactionOutcome::Failed { error }) => tool_detail(lines, error, width, rose()),
            Some(CompactionOutcome::Cancelled) => tool_detail(lines, "cancelled", width, rose()),
            _ => {}
        }
    }
}

enum StatusState {
    Pending,
    Report(StatusReport),
    Failed(String),
}

struct StatusRow {
    id: StatusId,
    state: StatusState,
}

impl StatusRow {
    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        match &self.state {
            StatusState::Pending => {
                lines.push(status_header("✧", lavender(), "status", None, width));
            }
            StatusState::Report(report) => render_status(lines, report, width),
            StatusState::Failed(error) => {
                let error = one_line(error);
                lines.push(status_header(
                    "✕",
                    rose(),
                    "status",
                    error.as_deref(),
                    width,
                ));
            }
        }
    }
}

struct WorkerReport {
    label: String,
    body: String,
    expanded: bool,
}

impl WorkerReport {
    fn new(text: &str) -> Self {
        let (label, body) = report_parts(text);
        // Never fold a request for input or an error into routine activity.
        let expanded = label.contains(" asks (")
            || label == "awaiting answer"
            || label.ends_with(" failed")
            || label.ends_with("stopped at the round limit");
        Self {
            label,
            body: body.trim().to_owned(),
            expanded,
        }
    }

    fn render(&self, lines: &mut Vec<Line<'static>>, width: usize) {
        let mark = if self.expanded { "▾ " } else { "▸ " };
        let mut header = Line::from(clip(mark, width).fg(accent()));
        // Only shorten ordinary runtime headings. Keep failures and legacy labels intact.
        let label = if !self.expanded
            && (self.label.contains(" · idle") || self.label.contains(" · running"))
        {
            self.label.split(" · ").next().unwrap_or(&self.label)
        } else {
            &self.label
        };
        header.push_span(
            clip(label, width.saturating_sub(header.width()))
                .fg(accent())
                .bold(),
        );
        let room = width.saturating_sub(header.width());
        if !self.expanded && room > 3 {
            // Render just the opening line, not a potentially large Markdown report.
            let mut preview = Vec::new();
            markdown::render(
                &mut preview,
                self.body.lines().next().unwrap_or_default(),
                room - 3,
            );
            if let Some(first) = preview.first() {
                let mut text = first.to_string();
                if preview.len() > 1 {
                    text.push('…');
                }
                header.push_span(" · ".fg(dim()));
                header.push_span(clip(&text, room - 3).fg(dim()));
            }
        }
        lines.push(header);
        if !self.expanded {
            return;
        }
        let start = lines.len();
        markdown::render(lines, &self.body, width);
        for line in &mut lines[start..] {
            for span in &mut line.spans {
                if span.style.fg == Some(ink()) {
                    span.style.fg = Some(secondary());
                }
            }
        }
    }
}

// Only called for runtime-marked reports. Do not interpret a user's pasted
// XML (or code in the body of a report) as an agent identity.
fn report_parts(text: &str) -> (String, &str) {
    if let Some((heading, body)) = text.split_once('\n') {
        if let Some(label) = heading.strip_prefix("Subagent ") {
            return (label.to_owned(), body);
        }
        // Pre-name transcripts used an XML wrapper.
        if heading.starts_with("<subagent ")
            && let Some(body) = body.strip_suffix("\n</subagent>")
        {
            let attr = |name: &str| heading.split_once(name)?.1.split_once('"').map(|(v, _)| v);
            let role = attr("name=\"").unwrap_or("Subagent");
            let id = attr("id=\"").unwrap_or("?");
            return (format!("{role} #{id}"), body);
        }
    }
    ("Subagent".into(), text)
}

fn agent_id(value: &serde_json::Value) -> Option<String> {
    value
        .as_str()
        .and_then(one_line)
        .or_else(|| value.as_u64().map(|id| format!("#{id}")))
}

fn argument_preview(name: &str, arguments: &serde_json::Value) -> Option<String> {
    // Providers may hand arguments over as raw JSON text, possibly cut short.
    let parsed;
    let arguments = match arguments {
        serde_json::Value::String(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return one_line(raw),
        },
        arguments => arguments,
    };
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| arguments.get(key).and_then(serde_json::Value::as_str))
            .and_then(one_line)
    };
    match name {
        "spawn_agent" => Some(format!("{} — {}", field(&["agent"])?, field(&["task"])?)),
        "spawn_worker" => field(&["task"]),
        "send_worker" | "send_agent" => Some(format!(
            "{} — {}",
            agent_id(&arguments["id"])?,
            field(&["message"])?
        )),
        "wait_worker" | "wait_agent" => Some(
            arguments["ids"]
                .as_array()?
                .iter()
                .filter_map(agent_id)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        "inspect_worker" | "close_worker" | "inspect_agent" | "close_agent" => {
            agent_id(&arguments["id"])
        }
        "web_fetch" => field(&["url"]),
        "web_search" => field(&["query"]),
        "read" | "write" | "edit" | "view_image" => field(&["path", "file_path"]),
        "bash" => field(&["command"]),
        _ => field(&[
            "path",
            "file_path",
            "file",
            "command",
            "cmd",
            "dir",
            "directory",
            "pattern",
            "query",
            "url",
            "name",
        ])
        .or_else(|| {
            // Unknown tools still get a preview when their arguments are small
            // enough to read as one blob, but never the empty `{}` placeholder.
            match arguments {
                serde_json::Value::Null => None,
                serde_json::Value::Object(map) if map.is_empty() => None,
                serde_json::Value::Array(items) if items.is_empty() => None,
                _ => serde_json::to_string(arguments)
                    .ok()
                    .and_then(|text| one_line(&text)),
            }
        }),
    }
}

fn one_line(text: &str) -> Option<String> {
    let text = clean(text).split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn tool_detail(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    for line in wrap(text, width.saturating_sub(4)) {
        lines.push(Line::from(vec!["  │ ".fg(dim()), line.fg(color)]));
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Context {
    #[default]
    Unknown,
    Reported(Usage),
    Compacted(Option<u32>),
}

// Snapshot just the message under the pointer, not the whole transcript.
struct DragRow {
    x: usize,
    text: String,
    join: Option<usize>,
}

impl DragRow {
    fn cells(&self) -> impl Iterator<Item = (usize, &str)> {
        self.text.graphemes(true).scan(self.x, |x, glyph| {
            let start = *x;
            *x += glyph.width();
            Some((start, glyph))
        })
    }
}

// Absolute transcript row, then display column. Both endpoint cells are included.
type Cell = (usize, usize);

struct Drag {
    start: usize,
    rows: Vec<DragRow>,
    anchor: Cell,
    head: Cell,
}

impl Drag {
    fn selected(&self, y: usize, x: usize, glyph: &str) -> bool {
        (y, x + glyph.width().saturating_sub(1)) >= self.anchor.min(self.head)
            && (y, x) <= self.anchor.max(self.head)
    }

    fn copy(&self) -> String {
        let mut text = String::new();
        let first = self.anchor.min(self.head).0.max(self.start);
        let last = self.anchor.max(self.head).0;
        for (i, row) in self.rows.iter().enumerate() {
            let y = self.start + i;
            if !(first..=last).contains(&y) {
                continue;
            }
            if y != first {
                match row.join {
                    Some(n) => text.extend(std::iter::repeat_n(' ', n)),
                    None => text.push('\n'),
                }
            }
            for (x, glyph) in row.cells() {
                if self.selected(y, x, glyph) {
                    text.push_str(glyph);
                }
            }
        }
        text
    }
}

#[derive(Default)]
pub struct Transcript {
    history: Vec<Entry>,
    pending: HashMap<String, usize>,
    reviewing: HashSet<String>,
    pub streaming: String,
    pending_reasoning: bool,
    live_reasoning: Option<usize>,
    lines: Vec<Line<'static>>,
    width: usize,
    reasoning_height: usize,
    offsets: Vec<usize>,
    pub area: Rect,
    visible_top: usize,
    stream_start: Option<usize>,
    drag: Option<Drag>,
    reveal: Option<usize>,
    pub context: Context,
    messages: usize,
    covered_messages: usize,
    pub top: Option<usize>,
    pub max_top: usize,
}

impl Transcript {
    pub fn reset(&mut self, history: ServerHistory) {
        *self = Self::default();
        for item in history.items {
            self.apply_item(item);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.history.is_empty() && self.streaming.is_empty() && !self.pending_reasoning
    }

    pub fn can_compact(&self) -> bool {
        self.messages > self.covered_messages
    }

    pub fn compacted(&mut self, covered_messages: usize, estimated_tokens: Option<u32>) {
        self.covered_messages = covered_messages;
        self.context = Context::Compacted(estimated_tokens);
    }

    fn invalidate(&mut self, index: usize) {
        if let Some(&start) = self.offsets.get(index) {
            if self.drag.as_ref().is_some_and(|drag| drag.start >= start) {
                self.drag = None;
            }
            self.lines.truncate(start);
            self.offsets.truncate(index);
        }
    }

    pub fn invalidate_theme(&mut self) {
        self.lines.clear();
        self.offsets.clear();
        self.drag = None;
    }

    pub fn toggle(&mut self, index: usize) {
        let expanded = match self.history.get_mut(index) {
            Some(Entry::Subagent(row)) => &mut row.expanded,
            Some(Entry::Tool(tool)) if tool.expandable() => &mut tool.expanded,
            Some(Entry::Reasoning(row)) => &mut row.expanded,
            Some(Entry::Compaction(row)) => &mut row.expanded,
            _ => return,
        };
        *expanded = !*expanded;
        self.reveal = Some(index);
        self.invalidate(index);
    }

    pub fn scroll_reasoning(&mut self, index: usize, amount: isize) -> bool {
        let Some(Entry::Reasoning(row)) = self.history.get_mut(index) else {
            return false;
        };
        let next = row.top.saturating_add_signed(amount).min(row.max_top);
        if !row.expanded || next == row.top {
            return false;
        }
        row.top = next;
        self.invalidate(index);
        true
    }

    pub fn visible_toggles(&self, height: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let top = self.visible_top;
        let first = self
            .offsets
            .partition_point(|&start| start <= top)
            .saturating_sub(1);
        self.offsets
            .iter()
            .enumerate()
            .skip(first)
            .take_while(move |&(_, &start)| start < top + height)
            .filter(|&(index, _)| match &self.history[index] {
                Entry::Reasoning(row) => !row.text.trim().is_empty(),
                Entry::Tool(tool) => tool.expandable(),
                Entry::Subagent(_) | Entry::Compaction(_) => true,
                _ => false,
            })
            .flat_map(move |(index, &start)| {
                let end = self
                    .offsets
                    .get(index + 1)
                    .copied()
                    .unwrap_or(self.lines.len());
                // Leave the report body available for drag-to-copy.
                let end = if matches!(self.history[index], Entry::Subagent(_)) {
                    start + 1
                } else {
                    end
                };
                (start.max(top)..end.min(top + height)).map(move |line| (line - top, index))
            })
    }

    pub fn begin_reasoning(&mut self) {
        self.pending_reasoning = true;
    }

    pub fn push_reasoning(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.pending_reasoning = false;
        }
        let index = *self.live_reasoning.get_or_insert_with(|| {
            self.history.push(Entry::Reasoning(ReasoningRow::default()));
            self.history.len() - 1
        });
        if let Entry::Reasoning(row) = &mut self.history[index] {
            let redraw = row.expanded || row.text.trim().is_empty();
            row.text.push_str(text);
            if redraw {
                self.invalidate(index);
            }
        }
    }

    fn take_stream(&mut self) -> Option<ReasoningRow> {
        self.streaming.clear();
        self.pending_reasoning = false;
        let index = self.live_reasoning.take()?;
        self.invalidate(index);
        if self.reveal == Some(index) {
            self.reveal = None;
        }
        match self.history.remove(index) {
            Entry::Reasoning(row) => Some(row),
            _ => unreachable!(),
        }
    }

    pub fn clear_stream(&mut self) {
        self.take_stream();
    }

    pub fn commit(&mut self, message: Message) {
        self.messages += 1;
        let mut live = self.take_stream();
        if let Some(usage) = message.usage {
            self.context = Context::Reported(usage);
        }
        if message.role == Role::Assistant
            && !message
                .parts
                .iter()
                .any(|part| matches!(part, Part::Reasoning { text } if !text.trim().is_empty()))
        {
            // Some streams supply a summary only in deltas, not the final message.
            let mut row = live.take().unwrap_or_default();
            if !row.text.trim().is_empty() {
                row.done = true;
                self.history.push(Entry::Reasoning(row));
            }
        }
        if message.subagent_report {
            self.history
                .push(Entry::Subagent(WorkerReport::new(&message.text())));
            return;
        }
        let speaker = match message.role {
            Role::User => Some("You"),
            Role::Assistant => Some("Celeste"),
            _ => None,
        };
        let mut in_message = false;
        for part in message.parts {
            if in_message && matches!(part, Part::ToolCall(_) | Part::ToolResult(_)) {
                self.history.push(Entry::MessageEnd);
                in_message = false;
            }
            match part {
                Part::Text { text } => {
                    let body = text.trim_matches(['\r', '\n']);
                    if body.is_empty() {
                        continue;
                    }
                    if !in_message && let Some(label) = speaker {
                        self.history.push(Entry::Speaker(label));
                        in_message = true;
                    }
                    self.history
                        .push(Entry::Text(message.role, body.to_owned()));
                }
                Part::Reasoning { text } => {
                    if !text.trim().is_empty() {
                        self.history.push(Entry::Reasoning(ReasoningRow {
                            text,
                            done: true,
                            ..live.take().unwrap_or_default()
                        }));
                    }
                }
                Part::Signature { .. } => (),
                Part::Attachment(_) if message.role == Role::Tool => (),
                Part::Attachment(file) => {
                    if !in_message && let Some(label) = speaker {
                        self.history.push(Entry::Speaker(label));
                        in_message = true;
                    }
                    self.history.push(Entry::Text(
                        Role::System,
                        format!(
                            "{} · {}",
                            file.name.as_deref().unwrap_or("Attachment"),
                            file.media_type
                        ),
                    ));
                }
                Part::ToolCall(call) => {
                    let reviewing = self.reviewing.contains(&call.id);
                    self.pending.insert(call.id, self.history.len());
                    self.history.push(Entry::Tool(ToolRow {
                        name: call.name,
                        arguments: Some(call.arguments),
                        result: None,
                        expanded: false,
                        reviewing,
                    }));
                }
                Part::ToolResult(result) => {
                    if let Some(index) = self.pending.remove(&result.id) {
                        self.set_result(index, result);
                    } else {
                        self.history.push(Entry::Tool(ToolRow {
                            name: result.tool.clone(),
                            arguments: None,
                            result: Some(Box::new(result)),
                            expanded: false,
                            reviewing: false,
                        }));
                    }
                }
            }
        }
        if in_message {
            self.history.push(Entry::MessageEnd);
        }
    }

    pub fn finish_tool(&mut self, result: ToolResult) {
        if let Some(&index) = self.pending.get(&result.id) {
            self.set_result(index, result);
        } else {
            self.reviewing.remove(&result.id);
        }
    }

    /// The automatic reviewer has started looking at this tool call.
    pub fn review_started(&mut self, call_id: &str) {
        self.reviewing.insert(call_id.to_owned());
        self.set_reviewing(call_id, true);
    }

    /// The reviewer finished, failed, or the call otherwise left review.
    pub fn review_finished(&mut self, call_id: &str) {
        self.reviewing.remove(call_id);
        self.set_reviewing(call_id, false);
    }

    fn set_reviewing(&mut self, call_id: &str, reviewing: bool) {
        let Some(&index) = self.pending.get(call_id) else {
            return;
        };
        let changed = if let Some(Entry::Tool(tool)) = self.history.get_mut(index) {
            let changed = tool.reviewing != reviewing;
            tool.reviewing = reviewing;
            changed
        } else {
            false
        };
        if changed {
            self.invalidate(index);
        }
    }

    fn set_result(&mut self, index: usize, result: ToolResult) {
        self.reviewing.remove(&result.id);
        if let Entry::Tool(tool) = &mut self.history[index] {
            if tool.expanded
                && tool.result.is_none()
                && self.top.is_none()
                && self
                    .offsets
                    .get(index)
                    .is_some_and(|line| *line >= self.max_top)
            {
                self.reveal = Some(index);
            }
            tool.result = Some(Box::new(result));
            tool.reviewing = false;
            self.invalidate(index);
        }
    }

    /// Append a journal entry, the server's record of something that happened
    /// to the thread rather than something said in it. New entries bring the
    /// view back to the tail, since they are the answer to what the user just
    /// did.
    pub fn apply_item(&mut self, item: ServerItem) {
        match item {
            HistoryItem::Message(message) => self.commit(message),
            HistoryItem::Compaction(record) => self.apply_compaction(record),
            HistoryItem::Configured(_) => (),
            HistoryItem::Custom(ServerExtension::Status(record)) => self.apply_status(record),
        }
    }

    /// Fold a compaction start/end pair into one tool-like row.
    pub fn apply_compaction(&mut self, record: CompactionRecord) {
        match record {
            CompactionRecord::Started {
                id,
                automatic,
                instructions,
            } => {
                if let Some(index) = self.compaction_index(id) {
                    if let Entry::Compaction(row) = &mut self.history[index] {
                        row.automatic = automatic;
                        row.instructions = instructions;
                    }
                    self.invalidate(index);
                } else {
                    self.history.push(Entry::Compaction(CompactionRow {
                        id,
                        automatic,
                        instructions,
                        outcome: None,
                        expanded: false,
                    }));
                    self.top = None;
                }
            }
            CompactionRecord::Ended { id, outcome } => {
                if let Some(index) = self.compaction_index(id) {
                    if let Entry::Compaction(row) = &mut self.history[index] {
                        row.outcome = Some(outcome);
                    }
                    self.invalidate(index);
                } else {
                    self.history.push(Entry::Compaction(CompactionRow {
                        id,
                        automatic: false,
                        instructions: None,
                        outcome: Some(outcome),
                        expanded: false,
                    }));
                    self.top = None;
                }
            }
        }
    }

    fn compaction_index(&self, id: CompactionId) -> Option<usize> {
        self.history
            .iter()
            .position(|entry| matches!(entry, Entry::Compaction(row) if row.id == id))
    }

    /// Fold a status request/completion pair into one status row or block.
    pub fn apply_status(&mut self, record: StatusRecord) {
        match record {
            StatusRecord::Requested { id } => {
                if self.status_index(id).is_none() {
                    self.history.push(Entry::Status(StatusRow {
                        id,
                        state: StatusState::Pending,
                    }));
                    self.top = None;
                }
            }
            StatusRecord::Received { id, report } => {
                self.update_status(id, StatusState::Report(report));
            }
            StatusRecord::Failed { id, error } => {
                self.update_status(id, StatusState::Failed(error));
            }
        }
    }

    fn status_index(&self, id: StatusId) -> Option<usize> {
        self.history
            .iter()
            .position(|entry| matches!(entry, Entry::Status(row) if row.id == id))
    }

    fn update_status(&mut self, id: StatusId, state: StatusState) {
        if let Some(index) = self.status_index(id) {
            if let Entry::Status(row) = &mut self.history[index] {
                row.state = state;
            }
            self.invalidate(index);
        } else {
            self.history.push(Entry::Status(StatusRow { id, state }));
            self.top = None;
        }
    }

    fn start_drag(&self, anchor: Cell) -> Option<Drag> {
        let (y, x) = anchor;
        let (start, role, body) = if y >= self.lines.len() {
            (
                self.stream_start?,
                Role::Assistant,
                self.streaming.trim_matches(['\r', '\n']),
            )
        } else {
            let index = self
                .offsets
                .partition_point(|&offset| offset <= y)
                .checked_sub(1)?;
            let start = self.offsets[index];
            match &self.history[index] {
                Entry::Text(role, body) => (start, *role, body.as_str()),
                Entry::Subagent(row) if row.expanded => {
                    (start + 1, Role::Assistant, row.body.as_str())
                }
                _ => return None,
            }
        };
        let mut rows = Vec::new();
        match role {
            Role::User => {
                wrap_plain(body, self.width, |part, continuation| {
                    rows.push(DragRow {
                        x: 0,
                        text: part.to_owned(),
                        join: continuation.then_some(0),
                    });
                });
            }
            Role::Assistant => {
                for (mut line, info) in markdown::selection_rows(body, self.width) {
                    let x = line
                        .spans
                        .drain(..info.skip)
                        .map(|span| span.width())
                        .sum::<usize>();
                    rows.push(DragRow {
                        x,
                        text: line.to_string(),
                        join: info.join,
                    });
                }
            }
            _ => return None,
        }
        let row = rows.get(y.checked_sub(start)?)?;
        if x < row.x || x >= row.x + row.text.width() {
            return None;
        }
        Some(Drag {
            start,
            rows,
            anchor,
            head: anchor,
        })
    }

    pub fn mouse(&mut self, event: MouseEvent) -> Option<String> {
        use MouseEventKind::{Down, Drag, Up};
        let point = (event.column, event.row).into();
        let cell = (
            self.visible_top + usize::from(event.row.saturating_sub(self.area.y)),
            usize::from(event.column.saturating_sub(self.area.x)),
        );
        match event.kind {
            Down(MouseButton::Left) => {
                self.drag = if self.area.contains(point) {
                    self.start_drag(cell)
                } else {
                    None
                };
            }
            Drag(MouseButton::Left) | Up(MouseButton::Left) => {
                let drag = self.drag.as_mut()?;
                drag.head = if event.row < self.area.y {
                    (0, 0)
                } else if event.row >= self.area.bottom() {
                    (usize::MAX, 0)
                } else {
                    cell
                };
                if event.kind == Up(MouseButton::Left) {
                    let drag = self.drag.take()?;
                    if drag.head != drag.anchor {
                        return Some(drag.copy()).filter(|text| !text.is_empty());
                    }
                }
            }
            _ => (),
        }
        None
    }

    pub fn highlight_selection(&self, buffer: &mut Buffer) {
        let Some(drag) = &self.drag else { return };
        if drag.head == drag.anchor {
            return;
        }
        for screen_y in self.area.y..self.area.bottom() {
            let y = self.visible_top + usize::from(screen_y - self.area.y);
            let Some(row) = y.checked_sub(drag.start).and_then(|i| drag.rows.get(i)) else {
                continue;
            };
            for (x, glyph) in row.cells() {
                if drag.selected(y, x, glyph) && x < usize::from(self.area.width) {
                    buffer[(self.area.x + x as u16, screen_y)]
                        .modifier
                        .insert(Modifier::REVERSED);
                }
            }
        }
    }

    pub fn scroll(&mut self, amount: isize) {
        let next = self
            .top
            .unwrap_or(self.max_top)
            .saturating_add_signed(amount);
        self.top = (next < self.max_top).then_some(next);
    }

    pub fn visible(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let reasoning_height = height.saturating_sub(1).clamp(1, 10);
        if self.width != width || self.reasoning_height != reasoning_height {
            self.drag = None;
            self.width = width;
            self.reasoning_height = reasoning_height;
            self.invalidate(0);
        }
        for entry in &mut self.history[self.offsets.len()..] {
            self.offsets.push(self.lines.len());
            match entry {
                Entry::Speaker(label) => speaker(&mut self.lines, label),
                Entry::Subagent(row) => row.render(&mut self.lines, width),
                Entry::MessageEnd => self.lines.push(Line::default()),
                Entry::Text(Role::Assistant, text) => {
                    markdown::render(&mut self.lines, text, width)
                }
                Entry::Text(role, text) => {
                    let color = if *role == Role::User { ink() } else { dim() };
                    plain(&mut self.lines, text, width, color);
                }
                Entry::Reasoning(row) => row.render(&mut self.lines, width, reasoning_height),
                Entry::Tool(tool) => tool.render(&mut self.lines, width),
                Entry::Compaction(row) => row.render(&mut self.lines, width),
                Entry::Status(row) => row.render(&mut self.lines, width),
            }
        }
        let committed = self.lines.len();
        let streaming = self.streaming.trim_matches(['\r', '\n']);
        self.stream_start = None;
        if !streaming.is_empty() {
            speaker(&mut self.lines, "Celeste");
            self.stream_start = Some(self.lines.len());
            markdown::render(&mut self.lines, streaming, width);
            self.lines.push(Line::default());
        }
        // A request without a summary follows the live reply, outside cached history.
        if self.pending_reasoning {
            self.lines.push(computing_header(false));
        }
        if let Some(index) = self.reveal.take() {
            let header = self.offsets[index];
            let end = self.offsets.get(index + 1).copied().unwrap_or(committed);
            let previous = self.top.unwrap_or(self.max_top);
            self.top = Some(previous.max(end.saturating_sub(height)).min(header));
        }
        self.max_top = self.lines.len().saturating_sub(height);
        // Don't let a streaming reply pull the text out from under the pointer.
        let follow = if self.drag.is_some() {
            self.visible_top
        } else {
            self.max_top
        };
        let top = self.top.unwrap_or(follow).min(self.max_top);
        if top == self.max_top {
            self.top = None;
        }
        self.visible_top = top;
        let visible = self.lines[top..].iter().take(height).cloned().collect();
        self.lines.truncate(committed);
        visible
    }
}

fn speaker(lines: &mut Vec<Line<'static>>, label: &'static str) {
    if lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(Line::default());
    }
    let color = if label == "You" { pink() } else { secondary() };
    lines.push(Line::from(label).fg(color).bold());
}

fn prefixed(lines: &mut Vec<Line<'static>>, text: &str, width: usize, prefix: &'static str) {
    for (index, line) in wrap(text, width.saturating_sub(prefix.width()))
        .into_iter()
        .enumerate()
    {
        let mark = if index == 0 {
            prefix.to_owned()
        } else {
            " ".repeat(prefix.width())
        };
        lines.push(Line::from(vec![mark.fg(accent()), Span::raw(line)]));
    }
}

fn render_status(lines: &mut Vec<Line<'static>>, report: &StatusReport, width: usize) {
    // Status is a block of its own, like a message: separate it from whatever
    // precedes it, and end it with a blank row so the next speaker does not
    // sit flush against the last bullet.
    if lines.last().is_none_or(|line| !line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.push(Line::from("Status · Main").fg(accent()).bold());
    if !report.summary.is_empty() {
        plain(lines, &report.summary, width, ink());
    }
    for (label, items) in [
        ("Completed", &report.completed),
        ("In progress", &report.in_progress),
        ("Blockers", &report.blockers),
        ("Next steps", &report.next_steps),
    ] {
        lines.push(Line::from(label).fg(accent()));
        if items.is_empty() {
            lines.push(Line::from("• None").fg(dim()));
        }
        for item in items {
            prefixed(lines, item, width, "• ");
        }
    }
    lines.push(Line::default());
}

fn plain(lines: &mut Vec<Line<'static>>, text: &str, width: usize, color: Color) {
    lines.extend(
        wrap(text, width)
            .into_iter()
            .map(|line| Line::from(line).fg(color)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    #[test]
    fn drag_highlights_then_copies_only_one_message() {
        use MouseEventKind::{Down, Drag, Up};
        let left = MouseButton::Left;
        let mut chat = Transcript::default();
        chat.commit(Message::user("a界bcdef\nsecond"));
        chat.commit(Message::assistant("ignored"));
        chat.area = Rect::new(2, 3, 6, 20);
        chat.visible(6, 20);
        // Neither the speaker label nor a plain click should copy.
        chat.mouse(mouse(Down(left), 2, 4));
        assert!(chat.mouse(mouse(Up(left), 4, 5)).is_none());
        chat.mouse(mouse(Down(left), 4, 5));
        assert!(chat.mouse(mouse(Up(left), 4, 5)).is_none());
        // Start in the second cell of a wide glyph and drag into the next message.
        chat.mouse(mouse(Down(left), 4, 5));
        chat.mouse(mouse(Drag(left), 3, 10));
        let mut buffer = Buffer::empty(chat.area);
        chat.highlight_selection(&mut buffer);
        assert!(!buffer[(2, 5)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(3, 5)].modifier.contains(Modifier::REVERSED));
        assert!(!buffer[(2, 10)].modifier.contains(Modifier::REVERSED));
        assert_eq!(
            chat.mouse(mouse(Up(left), 3, 10)).as_deref(),
            Some("界bcdef\nsecond")
        );
        assert!(chat.drag.is_none());
    }

    #[test]
    fn reverse_drag_copies_rendered_markdown_and_code_without_wrapping() {
        use MouseEventKind::{Down, Drag, Up};
        let left = MouseButton::Left;
        let text = "**hello** world\n\n```\n  some_long_code\n\n  end\n```";
        for streaming in [true, false] {
            let mut chat = Transcript::default();
            if streaming {
                chat.streaming = text.into();
            } else {
                chat.commit(Message::assistant(text));
            }
            chat.area = Rect::new(0, 0, 7, 30);
            let lines = chat.visible(7, 30);
            let y = lines
                .iter()
                .position(|line| line.to_string().ends_with("end"))
                .unwrap() as u16;
            chat.mouse(mouse(Down(left), 6, y));
            chat.mouse(mouse(Drag(left), 0, 0));
            assert_eq!(
                chat.mouse(mouse(Up(left), 0, 0)).as_deref(),
                Some("hello world\n\n  some_long_code\n\n  end")
            );
        }
    }

    #[test]
    fn dragging_holds_the_scrolled_view_until_release() {
        use MouseEventKind::{Down, Drag, Up};
        let left = MouseButton::Left;
        let mut chat = Transcript::default();
        chat.area = Rect::new(0, 0, 20, 3);
        chat.streaming = "one\ntwo\nthree".into();
        let before = chat.visible(20, 3);
        assert_eq!(before[0].to_string(), "two");
        chat.mouse(mouse(Down(left), 1, 0));
        chat.mouse(mouse(Drag(left), 2, 1));
        chat.streaming.push_str("\nfour");
        let during = chat.visible(20, 3);
        assert_eq!(during[0], before[0]);
        assert_eq!(
            chat.mouse(mouse(Up(left), 2, 1)).as_deref(),
            Some("wo\nthr")
        );
        assert_eq!(chat.visible(20, 3)[0].to_string(), "three");
    }

    #[test]
    fn streaming_and_committed_markdown_match_after_reflow() {
        let mut transcript = Transcript::default();
        transcript.commit(Message::user("**literal**"));
        transcript.streaming = "**Example**\n```rust\nlet value = 42;".into();
        let draft = transcript.visible(40, 20);
        assert_eq!(
            draft[..6]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["", "You", "**literal**", "", "Celeste", "Example"]
        );
        assert_eq!(draft[7].spans[1], Span::styled("let", accent()));
        assert_eq!(draft.last(), Some(&Line::default()));
        transcript.streaming.push_str("\n```");
        let narrow = transcript.visible(12, 20);
        assert!(narrow.len() > draft.len());
        transcript.commit(Message::assistant(transcript.streaming.clone()));
        assert_eq!(transcript.visible(12, 20), narrow);
        assert_eq!(transcript.visible(40, 20), draft);
    }

    #[test]
    fn wrap_and_clip_respect_graphemes_and_control_sequences() {
        assert_eq!(wrap("a界界\n\ncd", 3), ["a界", "界", "", "cd"]);
        assert_eq!(clip("e\u{301}界b", 3), "e\u{301}…");
        assert_eq!(clean("\x1b[2J\u{202e}abc"), "�[2J�abc");
    }

    #[test]
    fn status_is_local_and_keeps_history_and_stream_on_reflow() {
        let mut transcript = Transcript::default();
        let usage = Usage {
            input_tokens: 20,
            output_tokens: 5,
            ..Usage::default()
        };
        transcript.commit(Message::assistant("before").with_usage(usage));
        transcript.streaming.push_str("draft");
        transcript.apply_status(StatusRecord::Requested { id: StatusId(0) });
        transcript.apply_status(StatusRecord::Received {
            id: StatusId(0),
            report: StatusReport {
                summary: "Check progress".into(),
                completed: vec!["Built".into()],
                in_progress: vec!["Testing".into()],
                blockers: vec![],
                next_steps: vec!["Ship".into()],
            },
        });
        assert_eq!(transcript.context, Context::Reported(usage));
        for width in [80, 32] {
            let lines = transcript.visible(width, 40);
            assert_eq!(lines[4].style.fg, Some(accent()));
            assert_eq!(
                lines.iter().map(ToString::to_string).collect::<Vec<_>>(),
                [
                    "",
                    "Celeste",
                    "before",
                    "",
                    "Status · Main",
                    "Check progress",
                    "Completed",
                    "• Built",
                    "In progress",
                    "• Testing",
                    "Blockers",
                    "• None",
                    "Next steps",
                    "• Ship",
                    "",
                    "Celeste",
                    "draft",
                    "",
                ]
            );
        }
    }

    #[test]
    fn status_is_surrounded_by_newlines_like_a_message() {
        let show = |transcript: &mut Transcript| {
            transcript.apply_status(StatusRecord::Requested { id: StatusId(0) });
            transcript.apply_status(StatusRecord::Received {
                id: StatusId(0),
                report: StatusReport {
                    summary: "Check progress".into(),
                    completed: vec!["Built".into()],
                    in_progress: vec![],
                    blockers: vec![],
                    next_steps: vec![],
                },
            });
        };
        let visible = |transcript: &mut Transcript| {
            transcript
                .visible(60, 40)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };

        // A status report on its own still opens and closes with a blank row,
        // so it never sits flush against the viewport edge or the next block.
        let mut transcript = Transcript::default();
        show(&mut transcript);
        assert_eq!(
            visible(&mut transcript),
            [
                "",
                "Status · Main",
                "Check progress",
                "Completed",
                "• Built",
                "In progress",
                "• None",
                "Blockers",
                "• None",
                "Next steps",
                "• None",
                "",
            ]
        );

        // Between messages it is padded once, not twice: the trailing blank
        // replaces the one the next speaker would otherwise add.
        let mut transcript = Transcript::default();
        transcript.commit(Message::user("before"));
        show(&mut transcript);
        transcript.commit(Message::assistant("after"));
        assert_eq!(
            visible(&mut transcript),
            [
                "",
                "You",
                "before",
                "",
                "Status · Main",
                "Check progress",
                "Completed",
                "• Built",
                "In progress",
                "• None",
                "Blockers",
                "• None",
                "Next steps",
                "• None",
                "",
                "Celeste",
                "after",
                "",
            ]
        );
    }

    #[test]
    fn completed_tools_update_the_matching_row_across_redraws() {
        use celeste_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        transcript.commit(Message::tool_use(vec![
            ToolCall::new("a", "read", serde_json::json!({"path":"a"})),
            ToolCall::new("b", "read", serde_json::json!({"path":"b"})),
        ]));
        assert_eq!(transcript.visible(40, 10).len(), 2);
        transcript.commit(Message::answers(vec![ToolResult::ok(
            "b",
            "read",
            ToolOutput::text("contents"),
        )]));
        for width in [40, 60] {
            let lines = transcript.visible(width, 10);
            assert_eq!(lines.len(), 2);
            assert_eq!(lines[0].to_string(), "✧ read a");
            assert_eq!(lines[1].to_string(), "✦ read b");
            assert_eq!(lines[1].spans[0].style.fg, Some(mint()));
            assert_eq!(lines[1].spans[2].style.fg, Some(peach()));
            assert_eq!(lines[1].spans[4].style.fg, Some(secondary()));
        }
        transcript.toggle(1);
        let lines = transcript.visible(40, 10);
        assert_eq!(lines[0].to_string(), "✧ read a");
        assert_eq!(lines[1].to_string(), "✦ read b");
        assert_eq!(lines.last().unwrap().to_string(), "  │ contents");
    }

    #[test]
    fn subagent_reports_and_tool_rows_are_readable_on_replay() {
        use celeste_core::{ToolCall, ToolOutput, ToolResult};
        use serde_json::json;
        let mut transcript = Transcript::default();
        transcript.commit(Message::tool_use(vec![
            ToolCall::new(
                "s",
                "spawn_agent",
                json!({"agent":"reviewer","task":"Check migration"}),
            ),
            ToolCall::new(
                "m",
                "send_agent",
                json!({"id":"Ada","message":"Check tests"}),
            ),
            ToolCall::new("w", "wait_agent", json!({"ids":["Ada", "Eli"]})),
            ToolCall::new("i", "inspect_agent", json!({"id":"Eli"})),
            ToolCall::new("l", "list_agents", json!({})),
        ]));
        let mut spawned = ToolOutput::text("Spawned reviewer with id Ada");
        spawned.annotation = Some("Ada".into());
        transcript.commit(Message::answers(vec![
            ToolResult::ok("s", "spawn_agent", spawned),
            ToolResult::ok("l", "list_agents", ToolOutput::text(r#"[{"id":"Ada","name":"reviewer","status":"running","queued":1,"task":"Check tests"}]"#)),
        ]));
        for text in [
            "Subagent Ada · reviewer · task 1 · idle\n**Passed**",
            "<subagent id=\"2\" name=\"legacy\">\nOld report\n</subagent>",
        ] {
            let mut message = Message::user(text);
            message.subagent_report = true;
            transcript.commit(message);
        }
        let output = transcript
            .visible(100, 30)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for text in [
            "delegate Ada · reviewer — Check migration",
            "follow_up Ada — Check tests",
            "▸ Ada · Passed",
            "▸ legacy #2 · Old report",
        ] {
            assert!(output.contains(text), "{text} missing in {output}");
        }
        for hidden in ["wait_for", "inspect", "workers", "1 queued"] {
            assert!(!output.contains(hidden), "{output}");
        }
        assert!(!output.contains("<subagent") && !output.contains('{') && !output.contains("**"));
    }

    #[test]
    fn worker_reports_fold_independently_and_copy_without_the_rail() {
        let mut chat = Transcript::default();
        chat.area = Rect::new(0, 0, 40, 20);
        for name in ["Ada", "Basil"] {
            let mut message = Message::user(format!(
                "Subagent {name} · worker · task 1 · idle\n**Passed**\n\nMore details"
            ));
            message.subagent_report = true;
            chat.commit(message);
        }
        let folded = chat.visible(40, 20);
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[0].to_string(), "▸ Ada · Passed");
        assert_eq!(
            chat.visible_toggles(20).collect::<Vec<_>>(),
            [(0, 0), (1, 1)]
        );
        chat.toggle(0);
        let open = chat.visible(40, 20);
        assert!(open[0].to_string().starts_with("▾ Ada"));
        assert_eq!(open[1].to_string(), "Passed");
        assert_eq!(open.last(), folded.last());
        assert_eq!(
            chat.visible_toggles(20).collect::<Vec<_>>(),
            [(0, 0), (open.len() - 1, 1)]
        );
        chat.mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 1));
        assert_eq!(
            chat.mouse(mouse(MouseEventKind::Up(MouseButton::Left), 12, 1))
                .as_deref(),
            Some("Passed")
        );
        chat.toggle(0);
        assert_eq!(chat.visible(40, 20), folded);
        for width in 1..20 {
            assert!(
                chat.visible(width, 20)
                    .iter()
                    .all(|line| line.width() <= width)
            );
        }
    }

    #[test]
    fn worker_questions_and_errors_start_open() {
        for heading in [
            "Ada asks (reply with send_worker to Ada)",
            "Ada · worker · task 1 · failed",
            "awaiting answer",
            "Ada stopped at the round limit",
        ] {
            assert!(WorkerReport::new(&format!("Subagent {heading}\nDetails")).expanded);
        }
    }

    #[test]
    fn worker_coordination_only_appears_on_failure() {
        use celeste_core::{ToolCall, ToolOutput, ToolResult};
        use serde_json::json;
        for (name, label) in [
            ("list_workers", "workers"),
            ("inspect_worker", "inspect"),
            ("wait_worker", "wait_for"),
        ] {
            let mut transcript = Transcript::default();
            transcript.commit(Message::tool_use(vec![
                ToolCall::new("a", name, json!({})),
                ToolCall::new("b", name, json!({})),
                ToolCall::new("c", "close_worker", json!({"id":"Ada"})),
            ]));
            assert_eq!(transcript.visible(80, 10).len(), 1);
            assert!(transcript.visible_toggles(10).next().is_none());
            transcript.toggle(2);
            assert_eq!(transcript.visible(80, 10).len(), 1);
            transcript.finish_tool(ToolResult::ok("a", name, ToolOutput::text("ok")));
            assert_eq!(transcript.visible(80, 10).len(), 1);
            transcript.finish_tool(ToolResult::new("b", name, Err("worker unavailable")));
            let lines = transcript.visible(80, 10);
            assert_eq!(lines[0].to_string(), format!("✕ {label}"));
            assert_eq!(lines[1].to_string(), "✧ close Ada");
            transcript.toggle(1);
            assert!(
                transcript
                    .visible(80, 10)
                    .iter()
                    .any(|line| line.to_string().contains("worker unavailable"))
            );
        }
    }

    #[test]
    fn tool_rows_preview_the_target_on_one_line_and_keep_the_state_visible() {
        use celeste_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        transcript.commit(Message::tool_use(vec![
            ToolCall::new("a", "read", serde_json::json!({"path":"src/main.rs"})),
            ToolCall::new(
                "b",
                "write",
                serde_json::json!({"path":"notes.txt", "content":"x"}),
            ),
            ToolCall::new("c", "edit", serde_json::json!({"path":"lib.rs"})),
            ToolCall::new(
                "d",
                "bash",
                serde_json::json!({"command":"cargo test\n--all", "workdir":"src"}),
            ),
            ToolCall::new("e", "mcp_search", serde_json::json!({"query":"tool calls"})),
            // Raw JSON text from a provider still gets a parsed preview.
            ToolCall::new("f", "read", serde_json::json!(r#"{"path":"raw.txt"}"#)),
        ]));
        let lines = transcript.visible(80, 20);
        let rows: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(
            rows,
            [
                "✧ read src/main.rs",
                "✧ write notes.txt",
                "✧ edit lib.rs",
                "✧ bash cargo test --all",
                "✧ mcp_search tool calls",
                "✧ read raw.txt",
            ]
        );

        // A long preview is clipped while the status symbol stays visible.
        let narrow = transcript.visible(16, 20);
        assert_eq!(narrow[0].to_string(), "✧ read src/main…");

        // Results can supply a preview when the original call was not loaded.
        let mut orphan = Transcript::default();
        orphan.commit(Message::answers(vec![ToolResult::ok(
            "z",
            "write",
            ToolOutput {
                written: vec!["out.txt".into()],
                ..ToolOutput::text("Wrote out.txt")
            },
        )]));
        assert_eq!(orphan.visible(80, 10)[0].to_string(), "✦ write out.txt");
    }

    #[test]
    fn tools_show_auto_approval_until_their_result_arrives() {
        use celeste_core::{ToolCall, ToolOutput, ToolResult};
        let mut transcript = Transcript::default();
        // A review event may arrive before the committed tool call row.
        transcript.review_started("a");
        transcript.commit(Message::tool_use(vec![ToolCall::new(
            "a",
            "write",
            serde_json::json!({}),
        )]));
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "◇ write");
        transcript.review_finished("a");
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "✧ write");
        transcript.review_started("a");
        transcript.finish_tool(ToolResult::ok("a", "write", ToolOutput::text("done")));
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "✦ write");
        transcript.review_finished("a");
        assert_eq!(transcript.visible(40, 10)[0].to_string(), "✦ write");
    }

    #[test]
    fn live_reasoning_wraps_clamps_on_resize_and_clears_with_the_stream() {
        let mut transcript = Transcript::default();
        transcript.push_reasoning("\n");
        assert!(transcript.visible(12, 20).is_empty());
        transcript.push_reasoning(&"a".repeat(80));
        assert_eq!(transcript.visible(12, 20).len(), 1);
        transcript.toggle(0);
        assert_eq!(transcript.visible(12, 20).len(), 11);
        transcript.push_reasoning("more");
        let rows = transcript.visible(12, 20);
        assert_eq!(rows.len(), 11);
        assert!(transcript.scroll_reasoning(0, 3));
        assert_eq!(transcript.visible(12, 20)[10].to_string(), "  │ more");
        assert!(!transcript.scroll_reasoning(0, 3));
        assert_eq!(transcript.visible(100, 20).len(), 2);
        assert!(!transcript.scroll_reasoning(0, -3));
        transcript.clear_stream();
        assert!(transcript.visible(100, 20).is_empty());
        assert!(transcript.visible_toggles(20).next().is_none());
    }

    #[test]
    fn history_items_keep_their_place_among_messages() {
        let compaction = CompactionId(0);
        let status = StatusId(0);
        let history = ServerHistory::from_items(vec![
            HistoryItem::Configured(celeste_client::ConfiguredEntry {
                provider: "p".into(),
                model: "m".into(),
                context_window: None,
                reasoning: None,
            }),
            HistoryItem::Message(Message::user("first")),
            HistoryItem::Compaction(CompactionRecord::Started {
                id: compaction,
                automatic: true,
                instructions: Some("keep ids".into()),
            }),
            HistoryItem::Compaction(CompactionRecord::Ended {
                id: compaction,
                outcome: CompactionOutcome::Completed {
                    summary: "hidden summary".into(),
                    covered_messages: 1,
                    estimated_tokens: 5,
                },
            }),
            HistoryItem::Message(Message::assistant("second")),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status,
            })),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Received {
                id: status,
                report: StatusReport {
                    summary: "checkpoint reached".into(),
                    completed: vec![],
                    in_progress: vec![],
                    blockers: vec![],
                    next_steps: vec![],
                },
            })),
        ]);
        let mut transcript = Transcript::default();
        transcript.reset(history);
        let text = transcript
            .visible(60, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(!text.contains("model p:m"));
        assert!(!text.contains("hidden summary"));
        assert!(text.contains("✦ compact 1 message · ~5 tokens · automatic"));
        assert!(at("first") < at("✦ compact"));
        assert!(at("✦ compact") < at("second"));
        assert!(at("second") < at("checkpoint reached"));

        // Compaction details stay folded until the row is expanded.
        transcript.toggle(3);
        let text = transcript
            .visible(60, 40)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("│ keep ids"));
    }

    #[test]
    fn compaction_and_status_lifecycle_items_fold_into_rows() {
        let mut transcript = Transcript::default();
        let first = CompactionId(0);
        transcript.apply_compaction(CompactionRecord::Started {
            id: first,
            automatic: false,
            instructions: Some("Keep dates".into()),
        });
        assert_eq!(
            transcript.visible(60, 10)[0].to_string(),
            "✧ compact Keep dates"
        );
        transcript.apply_compaction(CompactionRecord::Ended {
            id: first,
            outcome: CompactionOutcome::Completed {
                summary: "summary".into(),
                covered_messages: 2,
                estimated_tokens: 20,
            },
        });
        let lines = transcript.visible(60, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].to_string(), "✦ compact 2 messages · ~20 tokens");

        let second = CompactionId(1);
        transcript.apply_compaction(CompactionRecord::Started {
            id: second,
            automatic: true,
            instructions: None,
        });
        transcript.apply_compaction(CompactionRecord::Ended {
            id: second,
            outcome: CompactionOutcome::Failed {
                error: "provider down".into(),
            },
        });
        let lines = transcript.visible(60, 10);
        assert_eq!(lines[1].to_string(), "✕ compact provider down");

        let status = StatusId(0);
        transcript.apply_status(StatusRecord::Requested { id: status });
        assert_eq!(transcript.visible(60, 10)[2].to_string(), "✧ status");
        transcript.apply_status(StatusRecord::Received {
            id: status,
            report: StatusReport {
                summary: "Ready".into(),
                completed: vec![],
                in_progress: vec![],
                blockers: vec![],
                next_steps: vec![],
            },
        });
        let text = transcript
            .visible(60, 20)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Status · Main") && text.contains("Ready"));
        assert!(!text.contains("✧ status"));

        let failed = StatusId(1);
        transcript.apply_status(StatusRecord::Requested { id: failed });
        transcript.apply_status(StatusRecord::Failed {
            id: failed,
            error: "offline".into(),
        });
        assert_eq!(
            transcript.visible(60, 20).last().unwrap().to_string(),
            "✕ status offline"
        );
    }

    #[test]
    fn commits_replace_stream_and_hidden_parts_stay_hidden() {
        let mut transcript = Transcript {
            streaming: "draft".into(),
            ..Default::default()
        };
        assert!(
            transcript
                .visible(40, 10)
                .iter()
                .any(|line| line.to_string() == "draft")
        );
        transcript.commit(Message::new(
            Role::Assistant,
            vec![
                Part::signature("secret"),
                Part::reasoning("thought"),
                Part::text("final"),
            ],
        ));
        assert_eq!(
            transcript
                .visible(40, 10)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["✦ computing ▸", "", "Celeste", "final", ""]
        );
        let header = &transcript.visible(40, 10)[0];
        assert_eq!(header.spans[0].style.fg, Some(mint()));
        assert_eq!(header.spans[1].style.fg, Some(lavender()));
    }
}

use std::{
    collections::VecDeque,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use arboard::Clipboard;
use celeste_core::{Attachment, Message, Part, Role};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::commands;

mod layout;
pub(crate) mod media;

use layout::{Layout, Position};

const PASTE: &str = "\0";
const HISTORY_LIMIT: usize = 64;
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// One atomic placeholder in the draft text (each placeholder is one `PASTE`
/// sentinel in `Draft::text`, stored here in the same order).
#[derive(Clone)]
enum Slot {
    Paste(Paste),
    Image(Image),
}

#[derive(Clone)]
struct Paste {
    text: Arc<str>,
    label: String,
}

#[derive(Clone)]
struct Image {
    attachment: Arc<Attachment>,
    label: String,
}

impl Slot {
    fn label(&self) -> &str {
        match self {
            Self::Paste(paste) => &paste.label,
            Self::Image(image) => &image.label,
        }
    }

    fn append(&self, out: &mut String) {
        match self {
            Self::Paste(paste) => out.push_str(&paste.text),
            Self::Image(image) => out.push_str(&image.label),
        }
    }
}

fn image_label(attachment: &Attachment) -> String {
    let name = attachment
        .name
        .as_deref()
        .map(|name| {
            name.chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect::<String>()
        })
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => format!("[image: {name}]"),
        None => "[image]".to_owned(),
    }
}

#[derive(Clone, Default)]
struct Draft {
    text: String,
    slots: Vec<Slot>,
    literal_slashes: Vec<usize>,
    cursor: usize,
    anchor: usize,
}

impl Draft {
    fn selection(&self) -> Range<usize> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }

    fn expanded(&self, range: Range<usize>) -> String {
        let first = self.text[..range.start].matches(PASTE).count();
        Self::expand(&self.text[range], &self.slots[first..])
    }

    fn expand(text: &str, slots: &[Slot]) -> String {
        let mut parts = text.split(PASTE);
        let mut result = parts.next().unwrap().to_owned();
        for (part, slot) in parts.zip(slots) {
            slot.append(&mut result);
            result.push_str(part);
        }
        result
    }

    fn replace(&mut self, range: Range<usize>, value: &str, slot: Option<Slot>) {
        let first = self.text[..range.start].matches(PASTE).count();
        let removed = self.text[range.clone()].matches(PASTE).count();
        self.slots.splice(first..first + removed, slot);
        let end = range.start + value.len();
        self.literal_slashes.retain_mut(|offset| {
            if *offset >= range.end {
                *offset = end + (*offset - range.end);
                true
            } else {
                *offset < range.start
            }
        });
        self.text.replace_range(range, value);
        self.cursor = self.boundary(end);
        self.anchor = self.cursor;
    }

    fn mark_literal(&mut self, start: usize) {
        if let Err(index) = self.literal_slashes.binary_search(&start) {
            self.literal_slashes.insert(index, start);
        }
    }

    fn boundary(&self, at: usize) -> usize {
        if at == self.text.len() || self.text.is_ascii() {
            return at;
        }
        self.text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .find(|&i| i >= at)
            .unwrap_or(self.text.len())
    }

    fn previous(&self, word: bool) -> usize {
        let before = &self.text[..self.cursor];
        if word {
            let target = before
                .unicode_word_indices()
                .next_back()
                .map_or(0, |(i, _)| i)
                .max(before.rfind(PASTE).unwrap_or(0));
            before
                .grapheme_indices(true)
                .rev()
                .find(|(i, _)| *i <= target)
                .map_or(0, |(i, _)| i)
        } else {
            before
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(i, _)| i)
        }
    }

    fn next(&self, word: bool) -> usize {
        let after = &self.text[self.cursor..];
        if !word {
            return self.cursor + after.graphemes(true).next().map_or(0, str::len);
        }
        let target = after
            .unicode_word_indices()
            .next()
            .map_or(after.len(), |(i, s)| i + s.len())
            .min(after.find(PASTE).map_or(after.len(), |i| i + PASTE.len()));
        self.boundary(self.cursor + target)
    }

    fn home(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn end(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .find('\n')
                .unwrap_or(self.text.len() - self.cursor)
    }

    fn layout(&self, width: u16) -> Layout<'_> {
        Layout::new(&self.text, &self.slots, width)
    }

    fn position(&self, width: u16) -> Position {
        self.layout(width).caret(self.cursor)
    }

    fn hit(&self, width: u16, row: usize, x: u16) -> usize {
        self.layout(width).hit(row, x)
    }
}

#[derive(Clone)]
enum DragKind {
    Char,
    Word(Range<usize>),
}

#[derive(Clone, Copy)]
struct Click {
    at: Instant,
    column: u16,
    row: u16,
}

#[derive(Default)]
pub(crate) struct Input {
    draft: Draft,
    undo: VecDeque<Draft>,
    redo: Vec<Draft>,
    clipboard: Option<Clipboard>,
    area: Rect,
    top: usize,
    goal: Option<u16>,
    drag: Option<DragKind>,
    last_click: Option<Click>,
    follow: bool,
}

impl Input {
    pub(crate) fn is_empty(&self) -> bool {
        self.draft.text.is_empty()
    }

    pub(crate) fn message(&self, set: &commands::CommandSet) -> Message {
        let text = set.unescape(&self.draft.text, &self.draft.literal_slashes);
        Self::compose(&text, &self.draft.slots)
    }

    fn compose(text: &str, slots: &[Slot]) -> Message {
        let mut parts = Vec::new();
        let mut splits = text.split(PASTE);
        let mut chunk = splits.next().unwrap_or_default().to_owned();
        let mut slots = slots.iter();
        for part in splits {
            match slots.next() {
                Some(Slot::Paste(paste)) => chunk.push_str(&paste.text),
                Some(Slot::Image(image)) => {
                    if !chunk.is_empty() {
                        parts.push(Part::text(std::mem::take(&mut chunk)));
                    }
                    parts.push(Part::Attachment((*image.attachment).clone()));
                }
                None => {}
            }
            chunk.push_str(part);
        }
        if !chunk.is_empty() || parts.is_empty() {
            parts.push(Part::text(chunk));
        }
        Message::new(Role::User, parts)
    }

    pub(crate) fn attachments(&self) -> impl Iterator<Item = &Attachment> + '_ {
        self.draft.slots.iter().filter_map(|slot| match slot {
            Slot::Image(image) => Some(image.attachment.as_ref()),
            _ => None,
        })
    }

    pub(crate) fn take(&mut self) -> String {
        let text = self.draft.expanded(0..self.draft.text.len());
        self.clear();
        text
    }

    pub(crate) fn clear(&mut self) {
        self.draft = Draft::default();
        self.undo.clear();
        self.redo.clear();
        self.top = 0;
        self.goal = None;
        self.drag = None;
        self.last_click = None;
        self.follow = false;
    }

    fn edit(&mut self, range: Range<usize>, text: &str, slot: Option<Slot>) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(self.draft.clone());
        self.redo.clear();
        self.goal = None;
        self.follow = true;
        self.last_click = None;
        self.draft.replace(range, text, slot);
    }

    fn insert(&mut self, text: &str) {
        self.edit(self.draft.selection(), text, None);
    }

    pub(crate) fn paste(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let range = self.draft.selection();
        let text = if text.contains('\r') {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text
        };
        let lines = text.lines().count();
        if lines < 4 && text.len() <= 1024 && !text.contains(PASTE) {
            let start = range.start;
            self.edit(range, &text, None);
            if !text.starts_with(char::is_whitespace)
                && let Some(slash) = self.draft.text[..start].rfind('/')
                && !self.draft.text[slash + 1..start].contains(char::is_whitespace)
            {
                self.draft.mark_literal(slash);
            }
            let offsets = &mut self.draft.literal_slashes;
            let first = offsets.partition_point(|&i| i < start);
            offsets.splice(
                first..first,
                text.match_indices('/').map(|(i, _)| start + i),
            );
        } else {
            let label = if lines > 1 {
                format!("[pasted {lines} lines]")
            } else {
                format!("[pasted {} chars]", text.chars().count())
            };
            let paste = Paste {
                text: text.into(),
                label,
            };
            self.edit(range, PASTE, Some(Slot::Paste(paste)));
        }
    }

    /// Inserts a prepared image as an inline, atomic placeholder. It replaces
    /// the selection, joins undo/redo history, and its position is the cursor
    /// position at call time. Load requests are prepared in the background and
    /// inserted in request order by the app.
    pub(crate) fn insert_attachment(&mut self, attachment: Attachment) {
        let label = image_label(&attachment);
        let image = Image {
            attachment: Arc::new(attachment),
            label,
        };
        self.edit(self.draft.selection(), PASTE, Some(Slot::Image(image)));
    }

    /// Handles an `Event::Paste` targeted at the composer. A terminal drop of
    /// one or more existing image files inserts nothing and returns the paths
    /// in drop order for background loading; all other text is pasted
    /// normally.
    pub(crate) fn composer_paste(&mut self, text: String) -> Vec<std::path::PathBuf> {
        if let Some(paths) = media::image_drop(&text) {
            return paths;
        }
        self.paste(text);
        Vec::new()
    }

    /// Whether the current inline command (starting at `start`) has any image
    /// placeholder in its arguments. Images earlier in the draft belong to the
    /// surrounding text and do not count.
    pub(crate) fn command_has_image(&self, start: usize) -> bool {
        let start = start.min(self.draft.text.len());
        let first = self.draft.text[..start].matches(PASTE).count();
        self.draft.slots[first..]
            .iter()
            .any(|slot| matches!(slot, Slot::Image(_)))
    }

    /// The user message carried by `/queue` or `/steer` arguments, keeping
    /// images inline and in draft order. The command name itself and spaces or
    /// tabs around the arguments are omitted.
    pub(crate) fn command_message(&self, start: usize, name: &str) -> Message {
        let text = &self.draft.text;
        let prefix = (start + 1 + name.len()).min(text.len());
        let first = text[..prefix].matches(PASTE).count();
        let mut message = Self::compose(&text[prefix..], &self.draft.slots[first..]);
        trim_message_parts(&mut message.parts);
        message
    }

    pub(crate) fn slash_token(&self, set: &commands::CommandSet) -> Option<Range<usize>> {
        let draft = &self.draft;
        if !draft.selection().is_empty() {
            return None;
        }
        set.token(&draft.text, draft.cursor, &draft.literal_slashes)
    }

    pub(crate) fn slash(&self, set: &commands::CommandSet) -> Option<String> {
        let token = self.slash_token(set)?;
        Some(self.draft.text[token.start + 1..self.draft.cursor].to_owned())
    }

    pub(crate) fn dismiss_slash(&mut self, set: &commands::CommandSet) {
        if let Some(token) = self.slash_token(set) {
            self.draft.mark_literal(token.start);
        }
    }

    pub(crate) fn command(&self, set: &commands::CommandSet) -> Option<commands::Invocation> {
        let draft = &self.draft;
        let mut command = set.parse(&draft.text, &draft.literal_slashes)?;
        if command.args.contains(PASTE) {
            let expanded = draft.expanded(command.start..draft.text.len());
            command.args = expanded[1 + command.command.name.len()..]
                .trim_matches([' ', '\t'])
                .to_owned();
        }
        Some(command)
    }

    pub(crate) fn remove_command(&mut self, start: usize) {
        self.edit(start..self.draft.text.len(), "", None);
    }

    pub(crate) fn complete_command(
        &mut self,
        set: &commands::CommandSet,
        name: &str,
        takes_args: bool,
    ) {
        let text = &self.draft.text;
        let range = self.slash_token(set).unwrap_or(text.len()..text.len());
        let mut completion = String::new();
        if range.start > 0 && !text[..range.start].ends_with(char::is_whitespace) {
            completion.push(' ');
        }
        completion.push('/');
        completion.push_str(name);
        let reuse_space = takes_args && text[range.end..].starts_with(char::is_whitespace);
        if takes_args && !reuse_space {
            completion.push(' ');
        }
        self.edit(range, &completion, None);
        if reuse_space {
            self.move_to(self.draft.next(false), false);
        }
    }

    fn move_to(&mut self, at: usize, extend: bool) {
        self.draft.cursor = at;
        if !extend {
            self.draft.anchor = at;
        }
        self.goal = None;
        self.follow = true;
    }

    fn vertical(&mut self, down: bool, extend: bool) {
        let width = if self.area.width == 0 {
            u16::MAX
        } else {
            self.area.width
        };
        let pos = self.draft.position(width);
        let x = self.goal.unwrap_or(pos.x);
        let row = if down {
            pos.row + 1
        } else {
            pos.row.saturating_sub(1)
        };
        let at = self.draft.hit(width, row, x);
        self.move_to(at, extend);
        self.goal = Some(x);
    }

    pub(crate) fn copy(&mut self, text: String) -> bool {
        self.clipboard().is_some_and(|c| c.set_text(text).is_ok())
    }

    fn clipboard(&mut self) -> Option<&mut Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard = Clipboard::new().ok();
        }
        self.clipboard.as_mut()
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.drag = None;
        self.last_click = None;
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
        let word = ctrl || key.modifiers.contains(KeyModifiers::ALT);
        let selection = self.draft.selection();
        let selected = !selection.is_empty();
        match key.code {
            Enter if shift || word => self.insert("\n"),
            Char('j') if ctrl => self.insert("\n"),
            Char('a' | 'A') if ctrl => {
                self.draft.anchor = 0;
                self.move_to(self.draft.text.len(), true);
            }
            Char('c' | 'C' | 'x' | 'X') if ctrl && selected => {
                let text = self.draft.expanded(selection);
                if self.copy(text) && matches!(key.code, Char('x' | 'X')) {
                    self.insert("");
                }
            }
            Char('v' | 'V') if ctrl => {
                if let Some(text) = self.clipboard().and_then(|c| c.get_text().ok()) {
                    self.paste(text);
                }
            }
            Char('z') if ctrl && !shift => {
                if let Some(previous) = self.undo.pop_back() {
                    self.redo.push(std::mem::replace(&mut self.draft, previous));
                    self.goal = None;
                    self.follow = true;
                }
            }
            Char('z' | 'Z' | 'y') if ctrl => {
                if let Some(next) = self.redo.pop() {
                    self.undo
                        .push_back(std::mem::replace(&mut self.draft, next));
                    self.goal = None;
                    self.follow = true;
                }
            }
            Char('w' | 'u') if ctrl => {
                let start = if key.code == Char('u') {
                    self.draft.home()
                } else {
                    self.draft.previous(true)
                };
                self.edit(
                    if selected {
                        selection
                    } else {
                        start..self.draft.cursor
                    },
                    "",
                    None,
                );
            }
            Char('e') if ctrl => self.move_to(self.draft.end(), shift),
            Char(c) if !word && !c.is_control() => self.insert(c.encode_utf8(&mut [0; 4])),
            Left | Right if selected && !shift && !word => {
                self.move_to(
                    if key.code == Left {
                        selection.start
                    } else {
                        selection.end
                    },
                    false,
                );
            }
            Left => self.move_to(self.draft.previous(word), shift),
            Right => self.move_to(self.draft.next(word), shift),
            Up | Down => self.vertical(key.code == Down, shift),
            Home => self.move_to(if ctrl { 0 } else { self.draft.home() }, shift),
            End => self.move_to(
                if ctrl {
                    self.draft.text.len()
                } else {
                    self.draft.end()
                },
                shift,
            ),
            Backspace | Delete if selected => self.insert(""),
            Backspace => self.edit(self.draft.previous(word)..self.draft.cursor, "", None),
            Delete => self.edit(self.draft.cursor..self.draft.next(word), "", None),
            Esc if selected => self.move_to(self.draft.cursor, false),
            _ => return false,
        }
        true
    }

    pub(crate) fn mouse(&mut self, mouse: MouseEvent) -> bool {
        self.mouse_at(mouse, Instant::now())
    }

    fn mouse_at(&mut self, mouse: MouseEvent, now: Instant) -> bool {
        use MouseEventKind::*;
        let area = self.area;
        if area.is_empty() {
            return false;
        }
        let inside = area.contains((mouse.column, mouse.row).into());

        match mouse.kind {
            ScrollUp | ScrollDown if inside => self.wheel(mouse.kind == ScrollUp, area),
            Down(MouseButton::Left) if inside => {
                let (at, cell) = self.pointer(area, mouse.column, mouse.row);
                let extend = mouse.modifiers.contains(KeyModifiers::SHIFT);
                let double = mouse.modifiers.is_empty()
                    && self.last_click.is_some_and(|click| {
                        click.column == mouse.column
                            && click.row == mouse.row
                            && now.saturating_duration_since(click.at) <= DOUBLE_CLICK
                    });
                if extend {
                    self.drag = Some(DragKind::Char);
                    self.last_click = None;
                    self.move_to(at, true);
                } else if double {
                    let word = word_range(&self.draft.text, at, cell);
                    self.draft.anchor = word.start;
                    self.draft.cursor = word.end;
                    self.goal = None;
                    self.follow = true;
                    self.drag = Some(DragKind::Word(word));
                    self.last_click = None;
                } else {
                    self.drag = Some(DragKind::Char);
                    self.move_to(at, false);
                    self.last_click = Some(Click {
                        at: now,
                        column: mouse.column,
                        row: mouse.row,
                    });
                }
                true
            }
            Drag(MouseButton::Left) if self.drag.is_some() => {
                self.last_click = None;
                let (at, cell) = self.pointer(area, mouse.column, mouse.row);
                match self.drag.clone().unwrap() {
                    DragKind::Char => self.move_to(at, true),
                    DragKind::Word(base) => {
                        let word = word_range(&self.draft.text, at, cell);
                        let (anchor, cursor) = if word.start < base.start {
                            (base.end, word.start)
                        } else if word.end > base.end {
                            (base.start, word.end)
                        } else {
                            (base.start, base.end)
                        };
                        self.draft.anchor = anchor;
                        self.draft.cursor = cursor;
                        self.goal = None;
                        self.follow = true;
                    }
                }
                true
            }
            Up(MouseButton::Left) if self.drag.is_some() => {
                if self
                    .last_click
                    .is_some_and(|click| click.column != mouse.column || click.row != mouse.row)
                {
                    self.last_click = None;
                }
                self.drag = None;
                true
            }
            _ => false,
        }
    }

    fn pointer(&self, area: Rect, column: u16, row: u16) -> (usize, Option<Range<usize>>) {
        let row = (self.top + row as usize).saturating_sub(area.y as usize);
        let x = column.saturating_sub(area.x);
        let layout = self.draft.layout(area.width);
        (
            layout.hit(row, x),
            layout.cell(row, x).map(|(start, end)| start..end),
        )
    }

    fn wheel(&mut self, up: bool, area: Rect) -> bool {
        let layout = self.draft.layout(area.width);
        let max_top = layout.rows().len().saturating_sub(area.height as usize);
        if max_top == 0 {
            return false;
        }
        self.top = if up {
            self.top.saturating_sub(3).min(max_top)
        } else {
            self.top.saturating_add(3).min(max_top)
        };
        self.follow = false;
        self.last_click = None;
        true
    }

    pub(crate) fn height(&self, width: u16) -> u16 {
        self.draft.layout(width).height()
    }

    pub(crate) fn render(&mut self, frame: &mut Frame, area: Rect, focused: bool) {
        let area = area.intersection(frame.area());
        if self.area.width != area.width {
            self.goal = None;
        }
        self.area = area;
        if area.is_empty() {
            return;
        }
        let layout = self.draft.layout(area.width);
        let cursor = layout.caret(self.draft.cursor);
        let height = area.height as usize;
        let max_top = layout.rows().len().saturating_sub(height);
        if self.follow {
            let mut top = self.top.min(max_top);
            if cursor.row < top {
                top = cursor.row;
            } else if cursor.row >= top + height {
                top = cursor.row + 1 - height;
            }
            self.top = top.min(max_top);
        } else {
            self.top = self.top.min(max_top);
        }

        let selection = self.draft.selection();
        for (offset, row) in layout.rows().iter().skip(self.top).take(height).enumerate() {
            let y = area.y + offset as u16;
            for cell in &row.cells {
                if cell.width == 0 || cell.x >= area.width {
                    continue;
                }
                let mut style = Style::default();
                if cell.paste {
                    style = style.add_modifier(Modifier::ITALIC | Modifier::BOLD);
                }
                if selection.contains(&cell.at) {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                frame.buffer_mut().set_stringn(
                    area.x + cell.x,
                    y,
                    cell.glyph,
                    usize::from(cell.width.min(area.width - cell.x)),
                    style,
                );
            }
        }
        if focused && cursor.row >= self.top && cursor.row < self.top + height {
            frame.set_cursor_position((
                area.x + cursor.x.min(area.width - 1),
                area.y + (cursor.row - self.top) as u16,
            ));
        }
    }
}

fn trim_message_parts(parts: &mut Vec<Part>) {
    if let Some(Part::Text { text }) = parts.first_mut() {
        *text = text.trim_start_matches([' ', '\t']).to_owned();
    }
    if matches!(parts.first(), Some(Part::Text { text }) if text.is_empty()) {
        parts.remove(0);
    }
    if let Some(Part::Text { text }) = parts.last_mut() {
        *text = text.trim_end_matches([' ', '\t']).to_owned();
    }
    if matches!(parts.last(), Some(Part::Text { text }) if text.is_empty()) {
        parts.pop();
    }
}

fn word_range(text: &str, at: usize, cell: Option<Range<usize>>) -> Range<usize> {
    let at = at.min(text.len());
    if let Some(cell) = cell {
        if &text[cell.clone()] == PASTE {
            return cell;
        }
        if let Some(word) = word_around(text, cell.start) {
            return word;
        }
        if let Some(space) = whitespace_around(text, cell.start) {
            return space;
        }
        return cell;
    }

    if at < text.len() && text[at..].starts_with(PASTE) {
        return at..at + PASTE.len();
    }
    if at >= PASTE.len() && text[..at].ends_with(PASTE) {
        return at - PASTE.len()..at;
    }
    let probe = if at < text.len() {
        at
    } else {
        text.char_indices().next_back().map_or(0, |(i, _)| i)
    };
    if let Some(word) = word_around(text, probe) {
        return word;
    }
    if let Some(space) = whitespace_around(text, probe) {
        return space;
    }
    text.grapheme_indices(true)
        .find(|(i, grapheme)| probe >= *i && probe < i + grapheme.len())
        .map_or(at..at, |(i, grapheme)| i..i + grapheme.len())
}

fn word_around(text: &str, at: usize) -> Option<Range<usize>> {
    text.unicode_word_indices()
        .find(|(start, word)| *start <= at && at < *start + word.len())
        .map(|(start, word)| start..start + word.len())
}

fn whitespace_around(text: &str, at: usize) -> Option<Range<usize>> {
    let mut start = at;
    while start > 0 {
        let ch = text[..start].chars().next_back().unwrap();
        if ch.is_whitespace() {
            start -= ch.len_utf8();
        } else {
            break;
        }
    }
    let mut end = at;
    while end < text.len() {
        let ch = text[end..].chars().next().unwrap();
        if ch.is_whitespace() {
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    (start < end).then_some(start..end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands;
    use crossterm::event::KeyCode::{Backspace, Char, Delete, Enter, Home, Left, Right, Tab, Up};
    use ratatui::{Terminal, backend::TestBackend};

    fn chat() -> &'static commands::CommandSet {
        &commands::chat::COMMANDS
    }

    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const NONE: KeyModifiers = KeyModifiers::NONE;

    fn press(input: &mut Input, code: KeyCode, modifiers: KeyModifiers) {
        assert!(input.key(KeyEvent::new(code, modifiers)));
    }

    fn render(input: &mut Input, area: Rect) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(36, 8)).unwrap();
        terminal
            .draw(|frame| input.render(frame, area, true))
            .unwrap();
        terminal
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: NONE,
        }
    }

    #[test]
    fn four_line_paste_renders_as_one_label_and_expands_on_submit() {
        for text in ["one\ntwo\nthree\nfour", "one\ntwo\nthree\nfour\n"] {
            let mut input = Input::default();
            input.paste(text.into());
            assert_eq!(input.height(30), 1);
            let mut terminal = render(&mut input, Rect::new(2, 1, 30, 2));
            let label = "[pasted 4 lines]";
            let row = terminal.backend().buffer();
            let shown: String = (2..2 + label.len() as u16)
                .map(|x| row[(x, 1)].symbol())
                .collect();
            assert_eq!(shown, label);
            assert_eq!(
                terminal.get_cursor_position().unwrap(),
                (2 + label.len() as u16, 1).into()
            );
            assert_eq!(input.take(), text);
            assert!(input.is_empty());
            press(&mut input, Char('z'), CTRL);
            assert!(input.is_empty());
        }
    }

    #[test]
    fn short_pastes_remain_editable_and_newlines_do_not_submit() {
        let mut input = Input::default();
        input.paste("one\r\ntwo".into());
        assert_eq!(input.height(30), 2);
        press(&mut input, Backspace, NONE);
        for (key, modifiers) in [
            (Enter, SHIFT),
            (Enter, KeyModifiers::ALT),
            (Char('j'), CTRL),
        ] {
            press(&mut input, key, modifiers);
        }
        assert!(!input.key(KeyEvent::new(Enter, NONE)));
        assert!(!input.key(KeyEvent::new(Tab, NONE)));
        assert!(!input.key(KeyEvent::new(Char('c'), CTRL)));
        assert!(!input.key(KeyEvent::new_with_kind(
            Char('x'),
            NONE,
            KeyEventKind::Release
        )));
        assert_eq!(input.take(), "one\ntw\n\n\n");
    }

    #[test]
    fn collapsed_pastes_are_atomic_even_next_to_literal_labels() {
        let mut input = Input::default();
        let first = "x".repeat(5000);
        let second = "a\nb\nc\nd";
        input.paste("[pasted 4 lines] ".into());
        input.paste(second.into());
        press(&mut input, Left, NONE);
        input.paste(first.clone());
        press(&mut input, Right, SHIFT);
        assert_eq!(input.draft.expanded(input.draft.selection()), second);
        press(&mut input, Delete, NONE);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.draft.text, "[pasted 4 lines] ");
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Char('z'), CTRL | SHIFT);
        assert_eq!(input.take(), format!("[pasted 4 lines] {first}"));
    }

    #[test]
    fn slash_completion_replaces_the_final_token_even_with_the_cursor_inside() {
        let mut input = Input::default();
        input.insert("前\nsee /model ");
        input.move_to("前\nsee /".len(), false);
        assert_eq!(input.slash(chat()).as_deref(), Some(""));
        press(&mut input, Right, NONE);
        assert_eq!(input.slash(chat()).as_deref(), Some("m"));
        input.complete_command(chat(), "title", true);
        input.insert("new");
        assert_eq!(input.take(), "前\nsee /title new");
    }

    #[test]
    fn palette_completion_appends_at_the_end_without_replacing_a_selection() {
        let mut input = Input::default();
        input.insert("draft");
        press(&mut input, Home, SHIFT);
        input.complete_command(chat(), "title", true);
        assert_eq!(input.message(chat()).text(), "draft /title ");
        press(&mut input, Char('z'), CTRL);
        input.insert("draft ");
        input.complete_command(chat(), "quit", false);
        assert_eq!(input.message(chat()).text(), "draft /quit");
        assert_eq!(input.command(chat()).unwrap().command.name, "quit");
    }

    #[test]
    fn selection_blocks_autocomplete_but_not_submission() {
        let mut input = Input::default();
        input.insert("/quit");
        press(&mut input, Left, SHIFT);
        assert_eq!(input.slash(chat()), None);
        assert_eq!(input.command(chat()).unwrap().command.name, "quit");
        input.dismiss_slash(chat());
        press(&mut input, Right, NONE);
        assert_eq!(input.slash(chat()).as_deref(), Some("quit"));
        assert!(input.command(chat()).is_some());
    }

    #[test]
    fn pasted_and_dismissed_slashes_follow_edits_and_history() {
        let mut input = Input::default();
        input.insert("/qui");
        input.dismiss_slash(chat());
        input.insert("t");
        assert!(input.command(chat()).is_none());
        press(&mut input, Home, NONE);
        input.paste("前 /quit\r\n".into());
        assert_eq!(
            input.draft.literal_slashes,
            ["前 ".len(), "前 /quit\n".len()]
        );
        press(&mut input, KeyCode::End, NONE);
        assert_eq!(input.slash(chat()), None);
        assert!(input.command(chat()).is_none());
        press(&mut input, Home, NONE);
        press(&mut input, Right, SHIFT);
        input.insert("/");
        assert_eq!(input.command(chat()).unwrap().start, "前 /quit\n".len());
        press(&mut input, Char('z'), CTRL);
        press(&mut input, Left, NONE);
        assert!(input.command(chat()).is_none());
        press(&mut input, Char('y'), CTRL);
        assert!(input.command(chat()).is_some());
        press(&mut input, KeyCode::End, NONE);
        press(&mut input, Char('u'), CTRL);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.message(chat()).text(), "前 /quit");
        assert!(input.command(chat()).is_none());
    }

    #[test]
    fn pasted_command_names_are_literal_but_pasted_arguments_are_allowed() {
        for (typed, pasted) in [("", "/quit"), ("/", "quit"), ("/ti", "tle unsafe")] {
            let mut input = Input::default();
            input.insert(typed);
            input.paste(pasted.into());
            assert_eq!(input.slash(chat()), None);
            assert!(input.command(chat()).is_none());
            assert_eq!(input.message(chat()).text(), format!("{typed}{pasted}"));
        }
        let mut input = Input::default();
        input.insert("/title");
        input.paste(" hello".into());
        assert_eq!(input.command(chat()).unwrap().args, "hello");
    }

    #[test]
    fn message_unescapes_typed_commands_outside_code_before_expanding_pastes() {
        let mut input = Input::default();
        input.insert(r"\/quit ` \/quit ` ");
        input.paste(r"\/quit ".into());
        input.paste("\0 \\/quit".into());
        input.insert(r" \/new ");
        input.paste("a\nb\nc\nd".into());
        assert_eq!(
            input.message(chat()).text(),
            "/quit ` \\/quit ` \\/quit \0 \\/quit /new a\nb\nc\nd"
        );
        assert!(input.take().starts_with(r"\/quit"));
    }

    #[test]
    fn command_expands_only_its_arguments_and_removal_is_undoable() {
        let mut input = Input::default();
        let prefix = "\0/quit";
        let lines = "a\nb\nc\nd";
        input.paste(prefix.into());
        input.insert("  /title  first ");
        input.paste(lines.into());
        input.insert(" last");
        let command = input.command(chat()).unwrap();
        assert_eq!(command.args, format!("first {lines} last"));
        input.remove_command(command.start);
        assert_eq!(input.message(chat()).text(), format!("{prefix}  "));
        press(&mut input, Char('z'), CTRL);
        assert_eq!(input.command(chat()).unwrap().args, command.args);
        assert_eq!(
            input.message(chat()).text(),
            format!("{prefix}  /title  first {lines} last")
        );
    }

    #[test]
    fn grapheme_editing_and_selection_cross_line_boundaries() {
        let mut input = Input::default();
        input.paste("e\u{301}界\nbody".into());
        press(&mut input, Home, NONE);
        press(&mut input, Left, SHIFT);
        press(&mut input, Left, SHIFT);
        assert_eq!(input.draft.expanded(input.draft.selection()), "界\n");
        press(&mut input, Char('!'), NONE);
        press(&mut input, Left, NONE);
        press(&mut input, Backspace, NONE);
        assert_eq!(input.take(), "!body");
    }

    #[test]
    fn wrap_scroll_and_vertical_motion_share_cell_coordinates() {
        let mut input = Input::default();
        input.paste("a界bcd\nx\na界b".into());
        assert_eq!(input.height(5), 4);
        let mut terminal = render(&mut input, Rect::new(2, 1, 5, 2));
        assert_eq!(terminal.get_cursor_position().unwrap(), (6, 2).into());
        assert_eq!(input.top, 2);
        press(&mut input, Up, NONE);
        assert!(input.draft.text[..input.draft.cursor].ends_with('x'));
        press(&mut input, Up, NONE);
        press(&mut input, Up, NONE);
        assert_eq!(&input.draft.text[..input.draft.cursor], "a界b");
        render(&mut input, Rect::new(2, 1, 5, 2));
        assert_eq!(input.top, 0);
        render(&mut input, Rect::new(0, 0, 1, 1));
        render(&mut input, Rect::default());
        assert_eq!(input.take(), "a界bcd\nx\na界b");
    }

    #[test]
    fn mouse_drag_selects_wrapped_graphemes_at_scrolled_offset() {
        use MouseEventKind::*;
        let mut input = Input::default();
        input.paste("start\na界bcd".into());
        render(&mut input, Rect::new(3, 2, 4, 2));
        let left = MouseButton::Left;
        assert!(!input.mouse(mouse(Down(left), 1, 1)));
        assert!(input.mouse(mouse(Down(left), 4, 2)));
        assert!(input.mouse(mouse(Drag(left), 4, 3)));
        assert!(input.mouse(mouse(Up(left), 4, 3)));
        assert!(!input.mouse(mouse(Drag(left), 4, 2)));
        assert_eq!(input.draft.expanded(input.draft.selection()), "界bc");
        let screen = render(&mut input, Rect::new(3, 2, 4, 2));
        let cells = screen.backend().buffer();
        assert!(cells[(4, 2)].modifier.contains(Modifier::REVERSED));
        assert!(!cells[(4, 3)].modifier.contains(Modifier::REVERSED));
        input.paste("-".into());
        assert_eq!(input.take(), "start\na-d");
    }

    fn shown(terminal: &Terminal<TestBackend>, area: Rect) -> Vec<String> {
        let cells = terminal.backend().buffer();
        (area.y..area.y + area.height)
            .map(|y| {
                (area.x..area.x + area.width)
                    .map(|x| cells[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn words_wrap_together_and_trailing_space_hangs() {
        let mut input = Input::default();
        input.insert("one two six");
        assert_eq!(input.height(7), 2);
        let area = Rect::new(1, 0, 7, 2);
        let terminal = render(&mut input, area);
        assert_eq!(shown(&terminal, area), ["one two", "six"]);

        let mut cjk = Input::default();
        cjk.insert("你好世界");
        assert_eq!(cjk.height(4), 2);
        let area = Rect::new(0, 0, 4, 2);
        let terminal = render(&mut cjk, area);
        // TestBackend leaves a blank symbol in the continuation cell of a
        // double-width glyph, so the collected strings show that cell.
        assert_eq!(shown(&terminal, area), ["你 好", "世 界"]);

        let mut long = Input::default();
        long.insert("abcdefghij");
        assert_eq!(long.height(4), 3);
        let area = Rect::new(0, 0, 4, 3);
        let terminal = render(&mut long, area);
        assert_eq!(shown(&terminal, area), ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn vertical_motion_and_selection_follow_wrapped_rows() {
        let mut input = Input::default();
        input.insert("one two six");
        let area = Rect::new(0, 0, 7, 2);
        render(&mut input, area);
        press(&mut input, Up, NONE);
        assert_eq!(&input.draft.text[..input.draft.cursor], "one");
        press(&mut input, KeyCode::Down, NONE);
        assert_eq!(input.draft.cursor, input.draft.text.len());

        input.draft.anchor = "one ".len();
        input.draft.cursor = input.draft.text.len();
        let terminal = render(&mut input, area);
        let cells = terminal.backend().buffer();
        for x in 4..7 {
            assert!(cells[(x, 0)].modifier.contains(Modifier::REVERSED));
        }
        for x in 0..3 {
            assert!(cells[(x, 1)].modifier.contains(Modifier::REVERSED));
        }
    }

    #[test]
    fn double_click_selects_words_and_drags_by_word() {
        use MouseEventKind::*;
        let left = MouseButton::Left;
        let now = Instant::now();
        let mut input = Input::default();
        input.insert("alpha beta gamma");
        let area = Rect::new(0, 0, 20, 2);
        render(&mut input, area);

        assert!(input.mouse_at(mouse(Down(left), 2, 0), now));
        assert!(input.mouse_at(mouse(Up(left), 2, 0), now + Duration::from_millis(10)));
        assert!(input.mouse_at(mouse(Down(left), 2, 0), now + Duration::from_millis(100)));
        assert_eq!(input.draft.expanded(input.draft.selection()), "alpha");
        assert!(input.mouse_at(mouse(Up(left), 2, 0), now + Duration::from_millis(110)));

        let later = now + Duration::from_millis(200);
        assert!(input.mouse_at(mouse(Down(left), 6, 0), later));
        assert!(input.mouse_at(mouse(Up(left), 6, 0), later + Duration::from_millis(10)));
        assert!(input.mouse_at(mouse(Down(left), 6, 0), later + Duration::from_millis(100)));
        assert_eq!(input.draft.expanded(input.draft.selection()), "beta");
        assert!(input.mouse_at(mouse(Drag(left), 12, 0), later + Duration::from_millis(110)));
        assert_eq!(input.draft.expanded(input.draft.selection()), "beta gamma");
        assert!(input.mouse_at(mouse(Up(left), 12, 0), later + Duration::from_millis(120)));

        // A slow second click is an ordinary click, not a word selection.
        let slow = later + Duration::from_secs(2);
        input.mouse_at(mouse(Down(left), 2, 0), slow);
        input.mouse_at(mouse(Up(left), 2, 0), slow + Duration::from_millis(10));
        input.mouse_at(mouse(Down(left), 2, 0), slow + Duration::from_millis(600));
        assert!(input.draft.selection().is_empty());
    }

    #[test]
    fn double_click_selects_a_whole_paste_and_wrapped_word() {
        use MouseEventKind::*;
        let left = MouseButton::Left;
        let now = Instant::now();
        let mut input = Input::default();
        let pasted = "one\ntwo\nthree\nfour";
        input.paste(pasted.into());
        let area = Rect::new(0, 0, 30, 2);
        render(&mut input, area);
        input.mouse_at(mouse(Down(left), 3, 0), now);
        input.mouse_at(mouse(Up(left), 3, 0), now + Duration::from_millis(10));
        input.mouse_at(mouse(Down(left), 3, 0), now + Duration::from_millis(100));
        assert_eq!(input.draft.expanded(input.draft.selection()), pasted);

        let mut wrapped = Input::default();
        wrapped.insert("one two six");
        let area = Rect::new(0, 0, 7, 2);
        render(&mut wrapped, area);
        let later = now + Duration::from_secs(2);
        wrapped.mouse_at(mouse(Down(left), 1, 1), later);
        wrapped.mouse_at(mouse(Up(left), 1, 1), later + Duration::from_millis(10));
        wrapped.mouse_at(mouse(Down(left), 1, 1), later + Duration::from_millis(100));
        assert_eq!(wrapped.draft.expanded(wrapped.draft.selection()), "six");
    }

    #[test]
    fn wheel_scrolls_the_input_independently_of_the_cursor() {
        use MouseEventKind::*;
        let mut input = Input::default();
        input.insert("line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8");
        let area = Rect::new(0, 0, 10, 3);
        let terminal = render(&mut input, area);
        assert_eq!(shown(&terminal, area), ["line6", "line7", "line8"]);
        assert_eq!(input.top, 5);

        let now = Instant::now();
        assert!(input.mouse_at(mouse(ScrollUp, 1, 1), now));
        assert_eq!(input.top, 2);
        let terminal = render(&mut input, area);
        assert_eq!(shown(&terminal, area), ["line3", "line4", "line5"]);
        assert_eq!(input.top, 2);
        assert!(input.draft.selection().is_empty());

        // Scrolling past either end is consumed while the input overflows.
        assert!(input.mouse_at(mouse(ScrollUp, 1, 1), now));
        assert!(input.mouse_at(mouse(ScrollUp, 1, 1), now));
        assert_eq!(input.top, 0);
        assert!(input.mouse_at(mouse(ScrollUp, 1, 1), now));
        assert_eq!(input.top, 0);
        assert!(input.mouse_at(mouse(ScrollDown, 1, 1), now));
        assert!(input.mouse_at(mouse(ScrollDown, 1, 1), now));
        assert_eq!(input.top, 5);
        assert!(input.mouse_at(mouse(ScrollDown, 1, 1), now));

        // Typing brings the cursor back into view.
        input.mouse_at(mouse(ScrollUp, 1, 1), now);
        press(&mut input, Char('x'), NONE);
        let terminal = render(&mut input, area);
        assert_eq!(shown(&terminal, area), ["line6", "line7", "line8x"]);
        assert_eq!(input.top, 5);
    }

    #[test]
    fn wheel_bubbles_when_outside_or_when_there_is_nothing_to_scroll() {
        use MouseEventKind::*;
        let mut input = Input::default();
        input.insert("one line");
        let area = Rect::new(2, 1, 10, 3);
        render(&mut input, area);
        let now = Instant::now();
        assert!(!input.mouse_at(mouse(ScrollUp, 3, 2), now));
        assert!(!input.mouse_at(mouse(ScrollDown, 0, 0), now));

        input.insert("\nline2\nline3\nline4\nline5");
        render(&mut input, area);
        assert!(input.mouse_at(mouse(ScrollUp, 3, 2), now));
        assert!(!input.mouse_at(mouse(ScrollUp, 1, 0), now));
    }

    fn image(path: &str, byte: u8) -> Attachment {
        Attachment::new(path, "image/png", vec![byte])
    }

    fn message_parts(input: &Input) -> Vec<Part> {
        input.message(chat()).parts
    }

    #[test]
    fn images_stay_inline_in_message_order_with_text_and_collapsed_pastes() {
        let mut input = Input::default();
        let one = image("dir/one.png", 1);
        let two = image("two.png", 2);
        input.insert("before ");
        input.paste("a\nb\nc\nd".into());
        input.insert_attachment(one.clone());
        input.paste("middle".into());
        input.insert_attachment(two.clone());
        input.insert(" after");
        let message = input.message(chat());
        assert_eq!(message.role, Role::User);
        assert_eq!(
            message.parts,
            vec![
                Part::text("before a\nb\nc\nd"),
                Part::Attachment(one.clone()),
                Part::text("middle"),
                Part::Attachment(two.clone()),
                Part::text(" after"),
            ]
        );
        // `.text()` only joins text parts; attachment order lives in `parts`.
        assert_eq!(message.text(), "before a\nb\nc\ndmiddle after");
        assert_eq!(input.attachments().cloned().collect::<Vec<_>>(), [one, two]);

        let mut only_image = Input::default();
        let solo = image("solo.png", 3);
        only_image.insert_attachment(solo.clone());
        assert_eq!(message_parts(&only_image), vec![Part::Attachment(solo)]);
    }

    #[test]
    fn image_placeholders_render_edit_atomically_and_survive_undo() {
        let mut input = Input::default();
        let pic = image("pic.png", 9);
        input.insert("x ");
        input.insert_attachment(pic.clone());
        input.insert(" y");
        let area = Rect::new(2, 1, 30, 1);
        let mut terminal = render(&mut input, area);
        assert_eq!(shown(&terminal, area), ["x [image: pic.png] y"]);
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            (area.x + "x [image: pic.png] y".len() as u16, area.y).into()
        );

        // Left/Right cross the whole placeholder and Backspace/Delete remove it
        // in one step rather than deleting one sentinel byte.
        let mut bare = Input::default();
        bare.insert("x");
        bare.insert_attachment(pic.clone());
        bare.insert("y");
        assert_eq!(bare.draft.text, format!("x{PASTE}y"));
        assert_eq!(bare.draft.cursor, 3);
        press(&mut bare, Left, NONE);
        assert_eq!(bare.draft.cursor, 2);
        press(&mut bare, Left, NONE);
        assert_eq!(bare.draft.cursor, 1);
        press(&mut bare, Right, NONE);
        assert_eq!(bare.draft.cursor, 2);
        press(&mut bare, Right, NONE);
        assert_eq!(bare.draft.cursor, 3);
        press(&mut bare, Left, NONE);
        press(&mut bare, Left, NONE);
        press(&mut bare, Delete, NONE);
        assert_eq!(bare.draft.text, "xy");
        assert_eq!(message_parts(&bare), vec![Part::text("xy")]);
        press(&mut bare, Char('z'), CTRL);
        assert_eq!(
            message_parts(&bare),
            vec![
                Part::text("x"),
                Part::Attachment(pic.clone()),
                Part::text("y"),
            ]
        );
        bare.move_to("x".len() + PASTE.len(), false);
        press(&mut bare, Backspace, NONE);
        assert_eq!(bare.draft.text, "xy");
        press(&mut bare, Char('z'), CTRL);
        assert_eq!(bare.draft.text, format!("x{PASTE}y"));

        // Double click selects the placeholder as one atom.
        let area = Rect::new(0, 0, 30, 2);
        render(&mut bare, area);
        let now = Instant::now();
        use MouseEventKind::*;
        let left = MouseButton::Left;
        bare.mouse_at(mouse(Down(left), 3, 0), now);
        bare.mouse_at(mouse(Up(left), 3, 0), now + Duration::from_millis(10));
        bare.mouse_at(mouse(Down(left), 3, 0), now + Duration::from_millis(100));
        assert_eq!(
            bare.draft.expanded(bare.draft.selection()),
            "[image: pic.png]"
        );

        let mut unnamed = Input::default();
        unnamed.insert_attachment(Attachment {
            name: None,
            pages: None,
            media_type: "image/png".into(),
            data: vec![1],
        });
        let terminal = render(&mut unnamed, Rect::new(0, 0, 20, 1));
        assert_eq!(shown(&terminal, Rect::new(0, 0, 20, 1)), ["[image]"]);
    }

    #[test]
    fn image_placeholders_join_undo_redo_and_keep_their_order() {
        let one = image("one.png", 1);
        let two = image("two.png", 2);
        let mut input = Input::default();
        input.insert("a");
        input.insert_attachment(one.clone());
        input.insert("b");
        input.insert_attachment(two.clone());
        input.insert("c");
        assert_eq!(
            message_parts(&input),
            vec![
                Part::text("a"),
                Part::Attachment(one.clone()),
                Part::text("b"),
                Part::Attachment(two.clone()),
                Part::text("c"),
            ]
        );

        press(&mut input, Char('z'), CTRL);
        assert_eq!(
            message_parts(&input),
            vec![
                Part::text("a"),
                Part::Attachment(one.clone()),
                Part::text("b"),
                Part::Attachment(two.clone()),
            ]
        );
        press(&mut input, Char('z'), CTRL);
        assert_eq!(
            message_parts(&input),
            vec![
                Part::text("a"),
                Part::Attachment(one.clone()),
                Part::text("b"),
            ]
        );
        press(&mut input, Char('z'), CTRL);
        assert_eq!(
            message_parts(&input),
            vec![Part::text("a"), Part::Attachment(one.clone())]
        );
        for _ in 0..3 {
            press(&mut input, Char('y'), CTRL);
        }
        assert_eq!(
            message_parts(&input),
            vec![
                Part::text("a"),
                Part::Attachment(one.clone()),
                Part::text("b"),
                Part::Attachment(two.clone()),
                Part::text("c"),
            ]
        );

        // Removing the second image leaves the first and all surrounding text.
        input.draft.anchor = "a".len() + PASTE.len() + "b".len();
        input.draft.cursor = input.draft.anchor + PASTE.len();
        press(&mut input, Backspace, NONE);
        assert_eq!(
            message_parts(&input),
            vec![
                Part::text("a"),
                Part::Attachment(one.clone()),
                Part::text("bc"),
            ]
        );
        press(&mut input, Char('z'), CTRL);
        assert_eq!(input.attachments().cloned().collect::<Vec<_>>(), [one, two]);
        assert_eq!(input.message(chat()).text(), "abc");
    }

    #[test]
    fn dropped_image_paths_request_loads_in_drop_order() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("my pictures");
        fs::create_dir_all(&folder).unwrap();
        let one = folder.join("one.png");
        let two = folder.join("two shot.webp");
        fs::write(&one, b"one").unwrap();
        fs::write(&two, b"two").unwrap();
        let one_text = one.to_string_lossy().into_owned();
        let two_text = two.to_string_lossy().into_owned();

        let mut input = Input::default();
        let one_escaped = one_text.replace(' ', "\\ ");
        let two_escaped = two_text.replace(' ', "\\ ");
        let paths = input.composer_paste(format!("'{two_text}' {one_escaped}"));
        assert_eq!(paths, [two.clone(), one.clone()]);
        assert!(input.is_empty());

        let paths = input.composer_paste(format!("{one_escaped}\n{two_escaped}"));
        assert_eq!(paths, [one.clone(), two.clone()]);
        assert!(input.is_empty());

        #[cfg(unix)]
        {
            let uri = format!("file://{}", two_text.replace(' ', "%20"));
            let paths = input.composer_paste(uri);
            assert_eq!(paths, [two.clone()]);
        }

        // Non-images, missing files and mixed lists fall back to literal paste.
        let note = folder.join("note.txt");
        fs::write(&note, b"text").unwrap();
        for literal in [
            note.to_string_lossy().into_owned(),
            folder.join("missing.png").to_string_lossy().into_owned(),
            format!("look at {one_text} and {}", note.display()),
            format!("{one_text} {}", note.display()),
        ] {
            let mut input = Input::default();
            let paths = input.composer_paste(literal.clone());
            assert!(paths.is_empty(), "{literal}");
            assert_eq!(input.message(chat()).text(), literal);
        }
    }

    #[test]
    fn command_helpers_read_only_arguments_after_the_command() {
        let one = image("one.png", 1);
        let two = image("two.png", 2);
        let mut input = Input::default();
        input.insert("earlier ");
        input.insert_attachment(one.clone());
        input.insert(" /queue");
        let start = input.command(chat()).unwrap().start;
        // The image before the command belongs to the surrounding text.
        assert!(!input.command_has_image(start));
        input.insert("  first ");
        input.insert_attachment(two.clone());
        input.insert(" last ");
        assert!(input.command_has_image(start));
        assert_eq!(
            input.command_message(start, "queue").parts,
            vec![
                Part::text("first "),
                Part::Attachment(two.clone()),
                Part::text(" last"),
            ]
        );
        // A command with only an image carries no empty text chunks.
        let mut only = Input::default();
        only.insert("/steer ");
        let start = only.command(chat()).unwrap().start;
        only.insert_attachment(two.clone());
        assert!(only.command_has_image(start));
        assert_eq!(
            only.command_message(start, "steer").parts,
            vec![Part::Attachment(two)]
        );
    }
}

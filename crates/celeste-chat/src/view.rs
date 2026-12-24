use std::{num::NonZeroU16, time::Duration};

use ratatui::{
    Frame,
    buffer::{CellDiffOption, CellWidth},
    layout::Rect,
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    app::{App, Deletion, Notice},
    menu::{Action, Page},
    transcript::{Context, clip, wrap},
};

use crate::theme::{accent, dim, ink, lavender, mint, peach, pink, rose};

/// Prompt shown in the composer while no turn is running, and the frames it is
/// replaced with while one is.
pub const PROMPT: &str = "›";
pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// `lib.rs` only repaints while a turn runs about every 160 ms, so stepping one
/// frame per gate keeps the animation in step with the frames we can paint.
const SPINNER_FRAME: Duration = Duration::from_millis(160);

pub(crate) fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + offset.min(area.height),
        area.width,
        u16::from(offset < area.height),
    )
}

// Let a modal cover the wrapped header if its body and actions would overlap.
fn modal_area(screen: Rect, main: Rect) -> Rect {
    if main.height < 5 {
        Rect::new(screen.x, screen.y, screen.width, main.bottom() - screen.y)
    } else {
        main
    }
}

// Dialogs keep one blank cell of padding on every side when the terminal has
// room. Small terminals drop the vertical padding rather than the content.
const DIALOG_PAD_X: u16 = 1;
const DIALOG_PAD_Y: u16 = 1;

fn dialog_bounds(bounds: Rect, width: u16, rows: u16) -> Rect {
    let width = width.min(bounds.width);
    let padded = rows.saturating_add(2 + DIALOG_PAD_Y * 2);
    let pad_y = u16::from(bounds.height >= padded) * DIALOG_PAD_Y;
    let height = rows.saturating_add(2 + pad_y * 2).min(bounds.height);
    Rect::new(
        bounds.x + (bounds.width - width) / 2,
        bounds.y + (bounds.height - height) / 2,
        width,
        height,
    )
}

fn celestial(title: &str, width: u16) -> Line<'static> {
    let room = usize::from(width.saturating_sub(8)).max(1);
    let star = Style::new().fg(accent()).bold();
    Line::from(vec![
        Span::styled(" ✦ ", star),
        Span::styled(clip(title, room), Style::new().fg(lavender()).bold()),
        Span::styled(" ✦ ", star),
    ])
}

pub(crate) fn dialog_block(title: &str, width: u16) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(dim()))
        .title(celestial(title.trim(), width))
}

pub(crate) fn dialog(frame: &mut Frame, bounds: Rect, width: u16, rows: u16, block: Block) -> Rect {
    let area = dialog_bounds(bounds, width, rows);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let pad_y = u16::from(inner.height > rows) * DIALOG_PAD_Y;
    let pad_x = if inner.width >= 4 { DIALOG_PAD_X } else { 0 };
    Rect::new(
        inner.x.saturating_add(pad_x),
        inner.y.saturating_add(pad_y),
        inner.width.saturating_sub(pad_x * 2),
        inner.height.saturating_sub(pad_y * 2),
    )
}

/// Flatten grouped dialog rows, separating non-empty sections with one blank
/// row when `gaps` is set. Wrapped lines within a section stay tight.
fn section_rows(sections: Vec<Vec<(Color, String)>>, gaps: bool) -> Vec<(Color, String)> {
    let mut rows = Vec::new();
    for (index, section) in sections
        .into_iter()
        .filter(|section| !section.is_empty())
        .enumerate()
    {
        if gaps && index > 0 {
            rows.push((dim(), String::new()));
        }
        rows.extend(section);
    }
    rows
}

pub(crate) fn button(frame: &mut Frame, area: &mut Rect, label: &str, style: Style) -> Rect {
    let text = clip(label, area.width.into());
    let bounds = Rect::new(area.x, area.y, text.width() as u16, 1);
    frame.render_widget(Span::styled(text, style), bounds);
    area.x += bounds.width;
    area.width -= bounds.width;
    bounds
}

fn context_label(context: Context, window: Option<u32>) -> String {
    // Tilde marks estimates from compaction rather than provider-reported usage.
    let (used, prefix) = match context {
        Context::Unknown => return String::new(),
        Context::Compacted(None) => return "context compacted".into(),
        Context::Compacted(Some(used)) => (u64::from(used), "~"),
        Context::Reported(u) => (u64::from(u.input_tokens) + u64::from(u.output_tokens), ""),
    };
    if let Some(limit) = window.filter(|&limit| limit > 0) {
        let ratio = (used as f64 / f64::from(limit)).clamp(0.0, 1.0);
        format!("{prefix}{:.0}% context", ratio * 100.0)
    } else {
        // Without a window percentage, fall back to the raw token total.
        format!("{prefix}{used} tokens")
    }
}

impl App {
    /// Draw only the active picker over a blank screen for standalone use.
    pub(crate) fn draw_picker(&mut self, frame: &mut Frame) {
        self.rows.clear();
        self.menu_area = Rect::default();
        let screen = frame.area();
        if screen.width < 32 || screen.height < 10 {
            frame.render_widget(
                Paragraph::new("Enlarge to 32 × 10\nEsc cancel").fg(dim()),
                screen,
            );
            return;
        }
        self.draw_prompt_or_menu(frame, screen, false);
        if let Some(Notice::Error(error)) = &self.notice {
            frame.render_widget(
                clip(error, screen.width.into()).fg(rose()),
                row(screen, screen.height.saturating_sub(1)),
            );
        }
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        self.reviewed = None;
        self.review_buttons.clear();
        self.pending_buttons.clear();
        self.deletion_buttons.clear();
        self.review_area = Rect::default();
        self.toggle_rows.clear();
        self.transcript.area = Rect::default();
        self.deletion_shown = false;
        self.hits.clear();
        self.rows.clear();
        self.session_rows.clear();
        self.menu_area = Rect::default();
        let screen = frame.area();
        if screen.width < 32 || screen.height < 10 {
            frame.render_widget(
                Paragraph::new("Enlarge to 32 × 10\nCtrl-Q to quit").fg(dim()),
                screen,
            );
            return;
        }
        if self.approvals.is_empty() && self.menus.last().is_some_and(|m| m.workers) {
            self.draw_workers(frame, screen);
            if let Some(Notice::Error(error)) = &self.notice {
                frame.render_widget(
                    clip(error, screen.width.into()).fg(rose()),
                    row(screen, screen.height - 1),
                );
            }
            return;
        }
        let top = self.header(frame, screen) + 1; // Leave a blank row below the header.
        let mut main = Rect::new(screen.x, screen.y + top, screen.width, screen.height - top);
        let slash = self.menus.last().is_some_and(|menu| menu.slash);
        let height = if self.on_list() {
            u16::from(slash)
        } else {
            self.input
                .height(screen.width - 2)
                .clamp(1, (main.height / 3).min(9))
        };
        if height > 0 {
            main.height -= height;
            self.composer(
                frame,
                Rect::new(screen.x, main.bottom(), screen.width, height),
            );
        }
        if !self.approvals.is_empty() {
            // Keep the conversation visible behind the modal, but leave out
            // other overlays so the approval gate is the only thing competing
            // for attention (and for input).
            if main.height > 0 {
                if self.on_list() {
                    self.session_list(frame, main);
                } else if !self.transcript.is_empty() {
                    self.draw_transcript(frame, main);
                }
            }
            self.review(frame, modal_area(screen, main));
            return;
        }
        if slash {
            self.draw_menu(frame, main);
            main.height -= self.menu_area.height;
        }
        // Keep one notification row between the transcript and the composer
        // so the two never touch, even when there is nothing to report.
        let (color, message) = match &self.notice {
            Some(Notice::Error(message)) => (rose(), message.as_str()),
            Some(Notice::Note(message)) => (accent(), message.as_str()),
            None => (dim(), ""),
        };
        let lines = wrap(message, main.width as usize);
        let height = lines.len().clamp(1, 4).min(main.height as usize) as u16;
        main.height -= height;
        for (n, line) in lines.iter().take(height.into()).enumerate() {
            frame.render_widget(
                line.as_str().fg(color),
                row(screen, main.bottom() - screen.y + n as u16),
            );
        }
        if !self.on_list() {
            self.draw_pending(frame, &mut main);
        }
        self.page_height = main.height.saturating_sub(1).max(1).into();
        if main.height > 0 {
            if self.on_list() {
                self.session_list(frame, main);
            } else if !self.transcript.is_empty() {
                self.draw_transcript(frame, main);
            }
        }
        if let Some(registration) = &self.registration {
            let (title, message, help) = registration.display();
            let block = dialog_block(&title, 64).title_bottom(help.fg(dim()));
            let area = dialog(frame, screen, 64, 1, block);
            frame.render_widget(Paragraph::new(message).fg(ink()), area);
        } else if let Some(target) = &self.deleting {
            self.deletion_shown = true;
            let main = modal_area(screen, main);
            let (question, label, risk) = match target {
                Deletion::Session(session) => (
                    "Delete session?",
                    format!("#{} · {}", session.id, session.title),
                    "Deletes the session and all of its threads. This cannot be undone.",
                ),
                Deletion::Thread { id, title } => (
                    "Delete thread?",
                    format!("#{id} · {title}"),
                    "Deletes this thread. This cannot be undone.",
                ),
            };
            let width = main.width.min(72).max(1);
            let text_width = usize::from(width.saturating_sub(4)).max(1);
            let risk_rows: Vec<(Color, String)> = wrap(risk, text_width)
                .into_iter()
                .map(|line| (rose(), line))
                .collect();
            let target_rows: Vec<(Color, String)> = wrap(&label, text_width)
                .into_iter()
                .map(|line| (ink(), line))
                .collect();
            let sections = vec![risk_rows, target_rows];
            let max_body = usize::from(if main.height >= 6 {
                main.height.saturating_sub(5)
            } else {
                main.height.saturating_sub(3)
            })
            .max(1);
            let content: usize = sections.iter().map(Vec::len).sum();
            // One row between sections, plus one before the actions. Drop both
            // rather than hide content or force a scroll on short terminals.
            let section_gaps = sections
                .iter()
                .filter(|s| !s.is_empty())
                .count()
                .saturating_sub(1);
            let show_gaps = content + section_gaps + 1 <= max_body;
            let lines = section_rows(sections, show_gaps);
            let body = lines.len().clamp(1, max_body);
            let action_gap = u16::from(show_gaps);
            let block = dialog_block(question, width);
            let area = dialog(frame, main, width, body as u16 + 1 + action_gap, block);
            for (i, (color, text)) in lines.iter().take(body).enumerate() {
                frame.render_widget(text.as_str().fg(*color), row(area, i as u16));
            }
            let mut actions = row(area, body as u16 + action_gap);
            let delete = button(
                frame,
                &mut actions,
                "[Delete Y]",
                Style::new().fg(rose()).bold(),
            );
            self.deletion_buttons.push((delete, true));
            button(frame, &mut actions, "  ", Style::default());
            let cancel = button(
                frame,
                &mut actions,
                "[Cancel N / Esc]",
                Style::new().fg(accent()).bold(),
            );
            self.deletion_buttons.push((cancel, false));
        } else if self.prompt.is_some() || (!self.menus.is_empty() && !slash) {
            let mut bounds = screen;
            bounds.height = main.bottom() - screen.y;
            self.draw_prompt_or_menu(frame, bounds, slash);
        }
    }

    /// The composer's leading glyph. A running turn spins in place of the
    /// prompt so progress is visible without a separate status line.
    /// Approvals freeze the frame because `lib.rs` stops repainting for them.
    fn spinner(&self) -> &'static str {
        let Some(start) = self.started else {
            return PROMPT;
        };
        let step = SPINNER_FRAME.as_millis();
        let frame = (start.elapsed().as_millis() / step) as usize % SPINNER.len();
        SPINNER[frame]
    }

    fn draw_pending(&mut self, frame: &mut Frame, area: &mut Rect) {
        if self.pending.is_empty() || area.height == 0 {
            return;
        }
        let max = 4usize.min(area.height as usize);
        let show_items = if self.pending.len() > max {
            max.saturating_sub(1)
        } else {
            self.pending.len()
        };
        let more = self.pending.len().saturating_sub(show_items);
        let height = show_items + usize::from(more > 0);
        if height == 0 {
            return;
        }
        area.height -= height as u16;
        let top = area.bottom();
        let visible: Vec<String> = self
            .pending
            .iter()
            .take(show_items)
            .map(|item| {
                let kind = match item.kind {
                    celeste_client::PendingKind::Interject => "⇢ steer ",
                    celeste_client::PendingKind::Say => "· queued ",
                };
                format!("{kind}{}", item.text)
            })
            .collect();
        for (index, text) in visible.into_iter().enumerate() {
            let line = Rect::new(area.x, top + index as u16, area.width, 1);
            let clear_width = 3.min(line.width);
            let clear_x = line.right().saturating_sub(clear_width);
            let usable = clear_x.saturating_sub(line.x).saturating_sub(1) as usize;
            let (color, id) = {
                let item = &self.pending[index];
                let color = if item.kind == celeste_client::PendingKind::Interject {
                    accent()
                } else {
                    dim()
                };
                (color, item.id)
            };
            frame.render_widget(Line::from(clip(&text, usable)).fg(color), line);
            let mut clear = Rect::new(clear_x, line.y, clear_width, 1);
            let target = button(frame, &mut clear, "[×]", Style::new().fg(accent()));
            self.pending_buttons.push((target, id));
        }
        if more > 0 {
            let summary = Rect::new(area.x, top + show_items as u16, area.width, 1);
            frame.render_widget(
                Line::from(format!("· +{more} more · /queue")).fg(dim()),
                summary,
            );
        }
    }

    fn draw_transcript(&mut self, frame: &mut Frame, area: Rect) -> u16 {
        self.transcript.area = area;
        let lines = self
            .transcript
            .visible(area.width.into(), area.height.into());
        let height = lines.len() as u16;
        self.toggle_rows.extend(
            self.transcript
                .visible_toggles(height.into())
                .map(|(offset, index)| (row(area, offset as u16), index)),
        );
        frame.render_widget(Paragraph::new(lines), area);
        self.transcript.highlight_selection(frame.buffer_mut());
        // Ratatui can emit an extra blank after a wide VS16 emoji when it
        // replaces text (e.g. a table rule). Crossterm writes that blank after
        // the glyph, shifting the rest of the row. Skip the covered cell just
        // as for other wide glyphs, without changing the measured width.
        let buffer = frame.buffer_mut();
        for pos in area.positions() {
            let cell = &mut buffer[pos];
            if cell.symbol().contains('\u{fe0f}') && cell.cell_width() == 2 {
                cell.set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::new(2).unwrap()));
            }
        }
        height
    }

    fn header(&mut self, frame: &mut Frame, screen: Rect) -> u16 {
        let gold = Style::new().fg(accent());
        let mut height = 1;
        let mut area = row(screen, 0);
        let brand = button(frame, &mut area, "✦ Celeste", gold.bold());
        self.hits.push((brand, Page::Workspaces));

        let list = self.on_list();
        let neutral = Style::new().fg(ink());
        let muted = Style::new().fg(dim());
        let mut lines: [Vec<(String, Style, Option<Page>)>; 2] = Default::default();
        if let Some(session) = &self.session {
            let title = self.current_thread().map_or(&session.title, |t| &t.title);
            lines[0].push((title.clone(), neutral.bold(), Some(Page::Sessions)));
            let usage = context_label(self.transcript.context, self.options.context_window);
            if !usage.is_empty() {
                lines[0].push((usage, muted, None));
            }
            let count = self.running_subagents;
            if count > 0 {
                let label = if count == 1 { "worker" } else { "workers" };
                let text = if self.waiting_for_subagents {
                    format!("Waiting for {count} {label} · type to steer")
                } else {
                    format!("{count} {label} running")
                };
                lines[0].push((text, gold, Some(Page::Workers)));
            } else if !self.instances.is_empty() {
                lines[0].push((
                    format!("{} idle", self.instances.len()),
                    gold,
                    Some(Page::Workers),
                ));
            }
        }
        if self.session.is_some() && self.thread.is_some() && self.live.is_none() {
            lines[0].push((
                "offline".into(),
                Style::new().fg(rose()),
                Some(Page::Reconnect),
            ));
        }
        let model = crate::models::label(&self.options.main_model());
        let worker = self
            .options
            .worker
            .as_ref()
            .map(crate::models::label)
            .unwrap_or_else(|| "off".into());
        lines[1].push((format!("Model: {model}"), neutral, Some(Page::Model)));
        lines[1].push((format!("Worker: {worker}"), neutral, Some(Page::Worker)));
        if let Some(session) = &self.session {
            let approval = if session.auto_approve {
                "Auto-approve ON"
            } else {
                "Auto-approve OFF"
            };
            lines[1].push((
                approval.into(),
                if session.auto_approve { gold } else { muted },
                Some(Page::AutoApprove),
            ));
        } else if self.auto_approve() {
            lines[1].push((
                "Next session: auto-approve ON".into(),
                gold,
                Some(Page::AutoApprove),
            ));
        }

        const SEP: &str = " ⋆ ";
        if list {
            // Keep the list header on one row. Preserve the approval toggle
            // before dropping the worker field or shortening the model name.
            let fields = &mut lines[1];
            let available = usize::from(area.width);
            let required: usize = fields
                .iter()
                .map(|(text, _, _)| SEP.width() + text.width())
                .sum();
            if required > available {
                fields.remove(1);
                if let Some((approval, _, _)) = fields.get_mut(1) {
                    *approval = "Auto-approve ON".into();
                    let reserved = approval.width() + 2 * SEP.width();
                    if available <= reserved + 7 {
                        fields.remove(0);
                    } else {
                        fields[0].0 = clip(&fields[0].0, available - reserved);
                    }
                }
            }
        }
        for (index, fields) in lines.into_iter().enumerate() {
            let mut fresh = false;
            if !list && index == 1 && height < screen.height - 4 {
                // Start the configuration line below the session line.
                area = row(screen, height);
                height += 1;
                fresh = true;
            }
            for (text, style, page) in fields {
                if fresh {
                    fresh = false;
                } else if list || SEP.width() + text.width() <= usize::from(area.width) {
                    button(frame, &mut area, SEP, Style::new().fg(dim()));
                } else if height < screen.height - 4 {
                    // Wrap whole fields, leaving room for the gap, chat, notice and prompt.
                    area = row(screen, height);
                    height += 1;
                }
                let bounds = button(frame, &mut area, &text, style);
                if let Some(page) = page {
                    self.hits.push((bounds, page));
                }
            }
        }
        height
    }

    fn session_list(&mut self, frame: &mut Frame, area: Rect) {
        if self.sessions.is_empty() {
            frame.render_widget("No sessions yet · /new to start".fg(dim()), row(area, 0));
            return;
        }
        let visible = area.height as usize;
        let start = self
            .selected
            .saturating_sub(visible / 2)
            .min(self.sessions.len().saturating_sub(visible));
        for (index, session) in self.sessions.iter().enumerate().skip(start).take(visible) {
            let mut rect = row(area, (index - start) as u16);
            self.session_rows.push((rect.y, index));
            let selected = index == self.selected;
            let style = Style::new().fg(if selected { accent() } else { ink() });
            button(frame, &mut rect, if selected { "› " } else { "  " }, style);
            let hint = clip(&format!("#{}", session.id), rect.width as usize / 2);
            let title = clip(&session.title, rect.width as usize - hint.width() - 1);
            button(frame, &mut rect, &title, style);
            frame.render_widget(Line::from(hint).right_aligned().fg(dim()), rect);
        }
    }

    fn composer(&mut self, frame: &mut Frame, mut area: Rect) {
        let glyph = self.spinner();
        frame.render_widget(
            glyph
                .fg(if glyph == PROMPT { pink() } else { lavender() })
                .bold(),
            row(area, 0),
        );
        area.x += 2;
        area.width -= 2;
        if self.on_list() {
            let menu = self.menus.last().unwrap();
            let command = clip(&format!("/{}", menu.query), usize::from(area.width - 1));
            frame.set_cursor_position((area.x + command.width() as u16, area.y));
            frame.render_widget(command, area);
        } else {
            let focused = self.registration.is_none()
                && self.prompt.is_none()
                && self.menus.last().is_none_or(|menu| menu.slash);
            self.input.render(frame, area, focused);
        }
    }

    fn draw_workers(&mut self, frame: &mut Frame, area: Rect) {
        let title = self.current_thread().map_or("Thread", |t| t.title.as_str());
        frame.render_widget(
            celestial(&format!("Celeste ⋆ Workers ⋆ {title}"), area.width),
            row(area, 0),
        );
        let status = format!(
            "{} running · {} idle",
            self.running_subagents,
            self.instances.len().saturating_sub(self.running_subagents)
        );
        frame.render_widget(status.fg(peach()), row(area, 1));
        let height = usize::from(area.height.saturating_sub(4));
        self.instance_scroll = self
            .instance_scroll
            .min(self.instances.len().saturating_sub(1));
        let start = self
            .instance_scroll
            .saturating_sub(height / 2)
            .min(self.instances.len().saturating_sub(height));
        if self.instances.is_empty() {
            frame.render_widget("No workers · /worker to configure".fg(dim()), row(area, 3));
        }
        if let Some(selected) = self.instances.get(self.instance_scroll) {
            frame.render_widget(
                clip(
                    &format!("{} · {}", selected.id, selected.model),
                    area.width.into(),
                )
                .fg(dim()),
                row(area, 2),
            );
        }
        self.menu_area = area;
        for (i, child) in self.instances.iter().enumerate().skip(start).take(height) {
            let rect = row(area, 3 + (i - start) as u16);
            self.rows.push((rect.y, i));
            let selected = i == self.instance_scroll;
            let mark = if selected { "›" } else { " " };
            let state = if child.running {
                "✧".fg(lavender())
            } else {
                "✦".fg(mint())
            };
            let queued = if child.queued > 0 {
                format!(" · {} queued", child.queued)
            } else {
                String::new()
            };
            let text = format!(" {}{queued}  {}", child.id, child.task);
            let color = if selected {
                accent()
            } else if child.running {
                ink()
            } else {
                dim()
            };
            frame.render_widget(
                Line::from(vec![
                    format!("{mark} ").fg(color),
                    state,
                    clip(&text, area.width.saturating_sub(3).into()).fg(color),
                ]),
                rect,
            );
        }
        let help = if self.subagent_command.is_empty() {
            "↑↓ select · Ctrl-X stop · Esc /back"
        } else {
            &self.subagent_command
        };
        frame.render_widget(help.fg(dim()), row(area, area.height - 1));
    }

    fn draw_prompt_or_menu(&mut self, frame: &mut Frame, bounds: Rect, slash: bool) {
        if let Some((prompt, input)) = &mut self.prompt {
            let block = dialog_block(prompt.label(), 72)
                .title_bottom(" Enter accept · Esc back ".fg(dim()));
            let mut area = dialog(frame, bounds, 72, 1, block);
            button(frame, &mut area, "› ", Style::new().fg(pink()).bold());
            input.render(frame, area, true);
        } else if !self.menus.is_empty() && !slash {
            self.draw_menu(frame, bounds);
        }
    }

    fn draw_menu(&mut self, frame: &mut Frame, area: Rect) {
        let menu = self.menus.last().unwrap();
        let filtered = menu.filtered();
        let models = menu.is_models();
        let available = area.height.saturating_sub(7).max(1) as usize;
        self.menu_area = if menu.slash {
            let rows = filtered.len().clamp(1, 12) as u16 + 1;
            let height = rows.min(area.height.saturating_sub(1));
            Rect::new(area.x, area.bottom() - height, area.width, height)
        } else {
            let capacity = available.min(12);
            let items = menu.choices.len().clamp(1, capacity) as u16;
            let rows = items + 1;
            let width = area
                .width
                .min(if menu.is_threads() || models { 96 } else { 72 });
            let help = if menu.is_threads() {
                if width >= 66 {
                    " ↑↓ · Enter open · Ctrl-P promote · Ctrl-D delete · Esc back "
                } else {
                    " Ctrl-P promote Ctrl-D delete "
                }
            } else if models {
                if width >= 68 {
                    " ←→ reasoning · Ctrl-F favourite · Ctrl-B budget · Enter apply "
                } else {
                    " ←→ effort · Ctrl-F ★ · Enter "
                }
            } else if menu.is_queue() {
                " ↑↓ · Enter drop · Delete drop · Esc back "
            } else {
                " ↑↓ · Enter select · Esc back "
            };
            let block = dialog_block(&menu.title, width).title_bottom(help.fg(dim()));
            dialog(frame, area, width, rows, block)
        };
        let area = self.menu_area;
        let title = if menu.slash {
            menu.title.as_str()
        } else if !menu.searchable {
            "Select an option"
        } else if menu.query.is_empty() {
            "Type to filter"
        } else {
            &menu.query
        };
        let count = if filtered.is_empty() {
            String::new()
        } else {
            format!("{} / {}", menu.selected + 1, filtered.len())
        };
        let mut header = row(area, 0);
        let width = (header.width as usize).saturating_sub(count.width() + 1);
        button(
            frame,
            &mut header,
            &clip(title, width),
            Style::new().fg(accent()).bold(),
        );
        frame.render_widget(Line::from(count).right_aligned().fg(dim()), header);
        if filtered.is_empty() {
            frame.render_widget("No matches".fg(dim()), row(area, 1));
        }
        let visible = area.height.saturating_sub(1) as usize;
        let start = menu
            .selected
            .saturating_sub(visible / 2)
            .min(filtered.len().saturating_sub(visible));
        for (index, choice) in filtered.iter().enumerate().skip(start).take(visible) {
            let mut rect = row(area, 1 + (index - start) as u16);
            self.rows.push((rect.y, index));
            let selected = index == menu.selected;
            button(
                frame,
                &mut rect,
                if selected { "› " } else { "  " },
                Style::new().fg(accent()),
            );
            let width = rect.width as usize;
            if models {
                let mut note = String::new();
                let entry = menu
                    .picker
                    .as_ref()
                    .and_then(|picker| picker.entry(&choice.action));
                if let Some(entry) = entry {
                    let level = entry
                        .config
                        .reasoning
                        .map_or_else(|| "default".into(), |r| r.to_string());
                    note = if selected {
                        format!("← {level} →")
                    } else {
                        level
                    };
                } else if !matches!(choice.action, Action::Model(..)) {
                    note = choice.hint.clone();
                }
                let note = clip(&note, width / 2);
                let room = width.saturating_sub(note.width() + 1);
                let mut label = rect;
                label.width = room as u16;
                if entry.is_some_and(|entry| entry.favourite) {
                    button(frame, &mut label, "★ ", Style::new().fg(accent()));
                }
                let name = if let Action::Model(provider, model) = &choice.action {
                    let provider = clip(
                        provider,
                        usize::from(label.width).saturating_sub(4).min(room / 2),
                    );
                    button(frame, &mut label, &provider, Style::new().fg(pink()));
                    button(frame, &mut label, " • ", Style::new().fg(dim()));
                    crate::models::short_name(model)
                } else {
                    &choice.label
                };
                button(
                    frame,
                    &mut label,
                    name,
                    Style::new().fg(if selected { accent() } else { ink() }),
                );
                frame.render_widget(
                    Line::from(note)
                        .right_aligned()
                        .fg(if selected { accent() } else { dim() }),
                    rect,
                );
                continue;
            }
            let label_space = choice.label.width().clamp(12, 14) + 1;
            let hint = clip(
                &choice.hint,
                (width * 2 / 3).min(width.saturating_sub(label_space)),
            );
            let label = clip(&choice.label, width.saturating_sub(hint.width() + 1));
            button(
                frame,
                &mut rect,
                &label,
                Style::new().fg(if selected { accent() } else { ink() }),
            );
            frame.render_widget(
                Line::from(hint)
                    .fg(if selected { ink() } else { dim() })
                    .right_aligned(),
                rect,
            );
        }
    }

    fn review(&mut self, frame: &mut Frame, area: Rect) {
        let request = self.approvals.front().unwrap();
        let id = request.id;
        let width = area.width.min(72).max(1);
        // One cell of padding on each side keeps the body off the border.
        let text_width = usize::from(width.saturating_sub(4)).max(1);
        let name = clip(
            &request.call.name,
            usize::from(width.saturating_sub(16)).max(1),
        );
        let args = &request.call.arguments;
        let path = match (args.get("path"), args.get("file_path")) {
            (Some(_), None) => "path",
            (None, Some(_)) => "file_path",
            _ => "",
        };
        let (risk, field, label) = match request.call.name.as_str() {
            "web_fetch" => (
                "Sends this URL over the network and returns untrusted page content.",
                "url",
                "URL",
            ),
            "web_search" => ("Sends this search query to DeepSeek.", "query", "Query"),
            "host_info" => (
                "Configured host probe runs outside the sandbox. It can reveal system information to the model.",
                "command",
                "Probe name",
            ),
            "read" => (
                "Reading outside the workspace can expose sensitive file contents to the model.",
                path,
                "Path",
            ),
            "write" => (
                "Creates or overwrites a file outside the workspace. Existing data can be lost and sensitive data exposed.",
                path,
                "Path",
            ),
            "edit" => (
                "Changes a file outside the workspace. Edits can destroy data and reveal sensitive contents to the model.",
                path,
                "Path",
            ),
            "view_image" => (
                "Viewing an image outside the workspace can expose its contents to the model.",
                path,
                "Path",
            ),
            "bash" | "shell"
                if args.get("unsandboxed").and_then(|value| value.as_bool()) == Some(true) =>
            {
                (
                    "Unsandboxed command with your user privileges. It can delete files and send sensitive data over the network.",
                    "command",
                    "Command",
                )
            }
            "bash" | "shell" => (
                "Running this command can change or delete files and reveal sensitive data to the model.",
                "command",
                "Command",
            ),
            _ => ("Unknown tool. Cannot verify the target.", "", ""),
        };
        let target = args
            .get(field)
            .and_then(|value| value.as_str())
            .filter(|s| !field.is_empty() && !s.trim().is_empty() && !s.contains('\0'));
        let valid = target.is_some();
        let risk_rows: Vec<(Color, String)> = wrap(risk, text_width)
            .into_iter()
            .map(|line| (rose(), line))
            .collect();
        let mut context_rows: Vec<(Color, String)> = Vec::new();
        if let Some(child) = &request.subagent {
            context_rows.extend(
                wrap(&format!("Worker: {child}"), text_width)
                    .into_iter()
                    .map(|line| (accent(), line)),
            );
        }
        if let Some(reason) = &request.reason {
            context_rows.extend(
                wrap(
                    &if matches!(request.call.name.as_str(), "web_fetch" | "web_search") {
                        reason.clone()
                    } else {
                        format!("Reviewer: {reason}")
                    },
                    text_width,
                )
                .into_iter()
                .map(|line| (accent(), line)),
            );
        }
        let mut detail_rows: Vec<(Color, String)> = Vec::new();
        if let Some(target) = target {
            detail_rows.extend(
                wrap(&format!("{label}: {target:?}"), text_width)
                    .into_iter()
                    .map(|line| (ink(), line)),
            );
            for (key, value) in args.as_object().unwrap() {
                if key != field {
                    detail_rows.extend(
                        wrap(&format!("{key:?}: {value:#}"), text_width)
                            .into_iter()
                            .map(|line| (ink(), line)),
                    );
                }
            }
        } else {
            detail_rows.extend(
                wrap(
                    &format!("Invalid target. Deny this request.\n{args:#}"),
                    text_width,
                )
                .into_iter()
                .map(|line| (ink(), line)),
            );
        }
        let sections = vec![risk_rows, context_rows, detail_rows];
        let has_error = matches!(self.notice, Some(Notice::Error(_)));
        // Leave some of the conversation visible around the popup when there
        // is room, but shrink it on small terminals instead of overflowing.
        let max_height = area
            .height
            .saturating_sub(area.height / 3)
            .max(8)
            .min(area.height);
        let chrome = 1 + u16::from(has_error);
        // Keep at least five body rows before spending height on blank lines.
        let padded = max_height >= chrome + 5 + 2 + DIALOG_PAD_Y * 2;
        let pad_y = if padded { DIALOG_PAD_Y } else { 0 };
        let max_inner = max_height.saturating_sub(2 + pad_y * 2);
        let max_body = usize::from(max_inner.saturating_sub(chrome)).max(1);
        let content: usize = sections.iter().map(Vec::len).sum();
        let section_gaps = sections
            .iter()
            .filter(|section| !section.is_empty())
            .count()
            .saturating_sub(1);
        // Drop all gaps together when content fills the dialog, so blank rows
        // never force scrolling before the approval can be granted.
        let chrome_gaps = 1 + usize::from(has_error);
        let show_gaps = content + section_gaps + chrome_gaps <= max_body;
        let lines = section_rows(sections, show_gaps);
        let body = lines.len().clamp(1, max_body);
        let gaps = u16::from(show_gaps) * (1 + u16::from(has_error));
        let inner_rows = body as u16 + chrome + gaps;
        self.page_height = body;
        let last = lines.len().saturating_sub(body);
        self.review_top = self.review_top.min(last);
        self.review_max = last.min(self.review_top + body);
        if self.review_top == last && valid {
            self.reviewed = Some(id);
        }
        let block = dialog_block(&format!("Approve {name}?"), width);
        self.review_area = dialog_bounds(area, width, inner_rows);
        let inner = dialog(frame, area, width, inner_rows, block);
        for (i, (color, text)) in lines.iter().skip(self.review_top).take(body).enumerate() {
            frame.render_widget(text.as_str().fg(*color), row(inner, i as u16));
        }
        if let Some(Notice::Error(error)) = &self.notice {
            let error_offset = u16::from(show_gaps && has_error);
            frame.render_widget(
                clip(error, text_width).fg(rose()),
                row(inner, body as u16 + error_offset),
            );
        }
        let actions_row = row(inner, inner_rows - 1);
        let mut actions = actions_row;
        if last > 0 {
            let range = format!(
                "↑↓ {}–{}/{}",
                self.review_top + 1,
                self.review_top + body,
                lines.len()
            );
            let range_width = range.width() as u16;
            // Keep the position indicator on the action row when it still
            // leaves room for both decisions.
            if actions.width > range_width + 32 {
                let mut range_area = actions;
                range_area.x = actions.right() - range_width;
                range_area.width = range_width;
                frame.render_widget(Line::from(range).fg(dim()), range_area);
                actions.width = actions.width - range_width - 1;
            }
        }
        if self.reviewed == Some(id) {
            let approve = button(
                frame,
                &mut actions,
                "[Approve Ctrl-Y]",
                Style::new().fg(mint()).bold(),
            );
            self.review_buttons.push((approve, id, true));
        } else {
            let hint = if valid {
                "↓ review to end"
            } else {
                "cannot approve"
            };
            button(
                frame,
                &mut actions,
                &format!("{hint:16}"),
                Style::new().fg(dim()),
            );
        }
        button(frame, &mut actions, "  ", Style::default());
        let deny = button(
            frame,
            &mut actions,
            "[Deny Ctrl-N]",
            Style::new().fg(rose()).bold(),
        );
        self.review_buttons.push((deny, id, false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use celeste_client::{Client, Endpoint, SessionInfo, SessionOptions, WorkspaceInfo};
    use celeste_core::{Message, Reasoning, Usage};
    use ratatui::{Terminal, backend::TestBackend};

    fn chat(title: &str) -> App {
        let mut app = App::new(
            Client::new(Endpoint {
                port: 0,
                token: String::new(),
            }),
            SessionOptions::new("provider", "model"),
            WorkspaceInfo {
                id: 1,
                name: "project".into(),
                directory: Some("/project".into()),
            },
        );
        app.session = Some(SessionInfo {
            id: 1,
            workspace_id: 1,
            main_thread_id: None,
            title: title.into(),
            auto_approve: false,
        });
        app
    }

    /// Draw the app and return one string per terminal row.
    fn rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn header_shows_live_subagents_and_steering_while_waiting() {
        use celeste_client::{Event, EventKind, ServerEvent, ThreadId};
        let mut app = chat("Notes");
        for (running, waiting, label) in [
            (2, false, "2 workers running"),
            (1, true, "Waiting for 1 worker · type to steer"),
            (0, false, ""),
        ] {
            app.receive(ServerEvent::Agent(Event::new(
                ThreadId::FIRST,
                EventKind::SubagentActivity {
                    running,
                    waiting,
                    instances: vec![],
                },
            )));
            let screen = rows(&mut app, 55, 13).join("\n");
            assert_eq!(screen.contains("worker"), running > 0);
            assert!(screen.contains(label));
        }
    }

    #[test]
    fn compact_header_prompt_and_transcript_use_the_terminal_background() {
        let mut app = chat("Notes");
        app.transcript
            .commit(Message::assistant("x".repeat(140)).with_usage(Usage {
                input_tokens: 42,
                output_tokens: 7,
                ..Usage::default()
            }));
        let mut terminal = Terminal::new(TestBackend::new(140, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| {
            (0..140)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert_eq!(line(0).trim_end(), "✦ Celeste ⋆ Notes ⋆ 49 tokens");
        assert_eq!(
            line(1).trim_end(),
            "Model: provider model default ⋆ Worker: off ⋆ Auto-approve OFF"
        );
        assert_eq!(line(2).trim_end(), "");
        assert_eq!(line(3).trim_end(), "");
        assert_eq!(line(4).trim_end(), "Celeste");
        assert_eq!(line(5), "x".repeat(140));
        assert_eq!(line(6).trim_end(), "");
        assert_eq!(line(10).trim_end(), "");
        assert_eq!(line(11).trim_end(), "›");
        assert_eq!(buffer[(0, 0)].fg, accent());
        assert_eq!(buffer[(6, 0)].fg, dim());
        assert_eq!(buffer[(9, 0)].fg, ink());
        assert_eq!(buffer[(17, 0)].fg, dim());
        for (page, color) in [
            (Page::Model, ink()),
            (Page::Worker, ink()),
            (Page::AutoApprove, dim()),
            (Page::Workspaces, accent()),
        ] {
            let (rect, _) = app.hits.iter().find(|(_, p)| *p == page).unwrap();
            assert_eq!(buffer[(rect.x, rect.y)].fg, color);
        }
        let (title, _) = app.hits.iter().find(|(_, p)| *p == Page::Sessions).unwrap();
        assert_eq!(buffer[(title.x, title.y)].fg, ink());
        assert_eq!(buffer[(0, 11)].fg, pink());
        assert!(buffer.content().iter().all(|cell| cell.bg == Color::Reset));

        app.options.context_window = Some(100);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let usage: String = (0..140)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect();
        assert_eq!(usage.trim_end(), "✦ Celeste ⋆ Notes ⋆ 49% context");
    }

    #[test]
    fn reasoning_sits_on_the_second_header_line_after_the_model() {
        let mut app = chat("Notes");
        app.options.reasoning = Some(Reasoning::High);
        let screen = rows(&mut app, 96, 12);
        assert_eq!(screen[0].trim_end(), "✦ Celeste ⋆ Notes");
        assert_eq!(
            screen[1].trim_end(),
            "Model: provider model high ⋆ Worker: off ⋆ Auto-approve OFF"
        );
        assert!(screen[2].trim().is_empty());
        assert!(
            app.hits
                .iter()
                .any(|(rect, page)| rect.y == 1 && *page == Page::Worker)
        );
        assert!(
            app.hits
                .iter()
                .any(|(rect, page)| rect.y == 1 && *page == Page::Model)
        );
    }

    #[test]
    fn narrow_header_wraps_whole_fields_and_moves_click_targets() {
        let mut app = chat("Notes");
        app.thread = Some(celeste_client::ThreadId(1));
        app.transcript.context = Context::Compacted(Some(49));
        let screen = rows(&mut app, 32, 10);
        assert_eq!(screen[0].trim_end(), "✦ Celeste ⋆ Notes ⋆ ~49 tokens");
        assert_eq!(screen[1].trim_end(), "offline");
        assert_eq!(screen[2].trim_end(), "Model: provider model default");
        assert_eq!(screen[3].trim_end(), "Worker: off ⋆ Auto-approve OFF");
        assert!(screen[4].trim().is_empty());
        assert!(
            app.hits
                .contains(&(Rect::new(14, 3, 16, 1), Page::AutoApprove))
        );
        assert!(
            app.hits
                .contains(&(Rect::new(0, 0, 6, 1), Page::Workspaces))
        );
        assert!(app.hits.contains(&(Rect::new(0, 1, 7, 1), Page::Reconnect)));
        assert!(app.hits.contains(&(Rect::new(9, 0, 5, 1), Page::Sessions)));
        assert!(app.hits.contains(&(Rect::new(0, 2, 29, 1), Page::Model)));
        assert!(app.hits.contains(&(Rect::new(0, 3, 11, 1), Page::Worker)));
    }

    #[test]
    fn header_and_notice_leave_padding_rows() {
        let mut app = chat("Notes");
        let text: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        app.transcript.commit(Message::assistant(text));
        let screen = rows(&mut app, 50, 12);
        assert_eq!(screen[0].trim_end(), "✦ Celeste ⋆ Notes");
        assert_eq!(
            screen[1].trim_end(),
            "Model: provider model default ⋆ Worker: off"
        );
        assert_eq!(screen[2].trim_end(), "Auto-approve OFF");
        assert!(screen[3].trim().is_empty());
        assert!(!screen[4].trim().is_empty());
        assert!(!screen[8].trim().is_empty());
        assert!(screen[9].trim().is_empty());
        assert!(screen[10].trim().is_empty());
        assert_eq!(screen[11].trim_end(), PROMPT);
    }

    #[test]
    fn a_running_turn_spins_in_place_of_the_prompt() {
        let mut app = chat("Notes");
        app.transcript.commit(Message::assistant("hello"));
        let idle = rows(&mut app, 60, 12);
        assert_eq!(idle.last().unwrap().trim_end(), PROMPT);

        app.started = Some(Instant::now());
        let busy = rows(&mut app, 60, 12);
        assert_eq!(busy.last().unwrap().trim_end(), SPINNER[0]);
        // Every row above the composer is untouched: a running turn no longer
        // takes a status row away from the transcript.
        assert_eq!(idle[..idle.len() - 1], busy[..busy.len() - 1]);

        // Frames follow elapsed time, so drawing the same instant twice cannot
        // skip a frame and a frozen app cannot drift.
        let past = |frames: u32| Some(Instant::now() - SPINNER_FRAME * frames);
        app.started = past(3);
        assert_eq!(
            rows(&mut app, 60, 12).last().unwrap().trim_end(),
            SPINNER[3]
        );
        app.started = past(SPINNER.len() as u32);
        assert_eq!(
            rows(&mut app, 60, 12).last().unwrap().trim_end(),
            SPINNER[0]
        );

        // A finished turn puts the prompt back.
        app.started = None;
        assert_eq!(rows(&mut app, 60, 12), idle);
    }
}

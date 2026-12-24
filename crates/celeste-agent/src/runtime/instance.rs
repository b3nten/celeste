//! Model-facing identity and bounded activity for a named conversation. The
//! numeric ThreadId stays private to the supervisor and its event stream.
use super::*;
use celeste_core::Role;
use serde::Serialize;
use std::collections::VecDeque;

const NAMES: &[&str] = &[
    "Ada", "Basil", "Cleo", "Dara", "Eli", "Fern", "Gus", "Hana", "Iris", "Jules", "Kai", "Lena",
    "Milo", "Nora", "Otis", "Pia", "Quinn", "Remy", "Sage", "Theo", "Uma", "Vera", "Will", "Xena",
    "Yara", "Zoe",
];

pub(super) fn alias(child: ThreadId) -> String {
    let index = child.get() - 1;
    let name = NAMES[(index % NAMES.len() as u64) as usize];
    match index / NAMES.len() as u64 {
        0 => name.into(),
        cycle => format!("{name}-{}", cycle + 1),
    }
}

fn excerpt(text: &str, limit: usize) -> String {
    let mut chars = text.trim().chars();
    let mut short: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        short.push('…');
    }
    short
}

struct Activity {
    brief: Option<String>,
    detail: String,
}

pub(super) struct Instance {
    pub role: String,
    pub model: String,
    tasks: VecDeque<String>,
    last_task: String,
    completed: usize,
    recent: VecDeque<Activity>,
}

#[derive(Clone, Serialize)]
pub(super) struct Summary {
    pub id: String,
    pub name: String,
    pub task: String,
    pub status: &'static str,
    pub running: bool,
    pub pending: usize,
    pub queued: usize,
    pub sequence: usize,
}

impl Instance {
    pub fn new(role: &Subagent, agent: &Agent, task: &str) -> Self {
        let spec = agent.model.spec();
        let mut instance = Self {
            role: role.name.clone(),
            model: format!("{}:{}", spec.provider, spec.name),
            tasks: VecDeque::new(),
            last_task: String::new(),
            completed: 0,
            recent: VecDeque::new(),
        };
        instance.enqueue(task);
        instance
    }

    pub fn enqueue(&mut self, task: &str) {
        self.tasks.push_back(
            excerpt(task, 160)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    pub fn busy(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub fn summary(&self, child: ThreadId) -> Summary {
        let pending = self.tasks.len();
        Summary {
            id: alias(child),
            name: self.role.clone(),
            task: self.tasks.front().unwrap_or(&self.last_task).clone(),
            status: if pending == 0 { "idle" } else { "running" },
            running: pending != 0,
            pending,
            queued: pending.saturating_sub(1),
            sequence: self.completed + usize::from(pending != 0),
        }
    }

    pub fn report(&mut self, child: ThreadId) -> Summary {
        self.last_task = self
            .tasks
            .pop_front()
            .expect("one report per accepted task");
        self.completed += 1;
        Summary {
            sequence: self.completed,
            task: self.last_task.clone(),
            ..self.summary(child)
        }
    }

    pub fn record(&mut self, event: &EventKind) {
        let (brief, detail) = match event {
            EventKind::Committed { content }
                if matches!(content.role, Role::Assistant | Role::User) =>
            {
                let text = content.text();
                if text.trim().is_empty() {
                    return;
                }
                if content.role == Role::User {
                    // The compact header already describes the current task.
                    (None, format!("Task: {}", excerpt(&text, 1200)))
                } else {
                    let first = text.trim().lines().next().unwrap_or_default();
                    (
                        Some(format!("Reply: {}", excerpt(first, 120))),
                        format!("Reply: {}", excerpt(&text, 1200)),
                    )
                }
            }
            EventKind::ToolRequested { call } => {
                let mut label = call.name.clone();
                if let Some(target) = ["path", "command", "query"]
                    .iter()
                    .find_map(|key| call.arguments.get(*key)?.as_str())
                {
                    label.push(' ');
                    label.push_str(&excerpt(target.lines().next().unwrap_or_default(), 96));
                }
                (
                    Some(label),
                    format!(
                        "Call {}: {}",
                        call.name,
                        excerpt(&call.arguments.to_string(), 500)
                    ),
                )
            }
            EventKind::ToolFinished(result) => {
                // The driver executes tool calls sequentially. Fold the outcome
                // into the preceding call rather than echoing its output.
                if let Some(line) = self.recent.back_mut().and_then(|item| item.brief.as_mut()) {
                    if let Some(code) = result.output.exit_code.filter(|code| *code != 0) {
                        line.push_str(&format!(" (exit {code})"));
                    } else {
                        line.push_str(&format!(" ({:?})", result.status));
                    }
                }
                (
                    None,
                    format!(
                        "Result {} ({:?}): {}",
                        result.tool,
                        result.status,
                        excerpt(result.text(), 1200)
                    ),
                )
            }
            _ => return,
        };
        if self.recent.len() == 16 {
            self.recent.pop_front();
        }
        self.recent.push_back(Activity { brief, detail });
    }

    pub fn inspect(&self, child: ThreadId, detailed: bool) -> String {
        let s = self.summary(child);
        let mut text = format!(
            "{} ({}, {}) · {} · pending: {} · queued: {}\nTask {}: {}",
            s.id, s.name, self.model, s.status, s.pending, s.queued, s.sequence, s.task
        );
        for task in self.tasks.iter().skip(1).take(if detailed { 6 } else { 2 }) {
            text.push_str(&format!("\nQueued: {task}"));
        }
        if detailed {
            for item in &self.recent {
                text.push('\n');
                text.push_str(&item.detail);
            }
        } else {
            let recent = self
                .recent
                .iter()
                .rev()
                .filter_map(|item| item.brief.as_deref())
                .take(5)
                .collect::<Vec<_>>();
            for line in recent.into_iter().rev() {
                text.push('\n');
                text.push_str(line);
            }
        }
        text
    }
}

impl Summary {
    pub fn terminal(mut self, status: &'static str) -> Self {
        self.running = false;
        self.status = status;
        self.pending = 0;
        self.queued = 0;
        self
    }

    pub fn heading(&self) -> String {
        let mut text = format!(
            "Subagent {} · {} · task {} · {}",
            self.id, self.name, self.sequence, self.status
        );
        if self.running {
            text.push_str(&format!(
                " · pending: {} · queued: {}",
                self.pending, self.queued
            ));
        }
        text
    }
}

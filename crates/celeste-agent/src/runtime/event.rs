use super::{CompactionOutcome, CompactionRecord, ConfiguredEntry, HistoryItem};
use celeste_core::{Delta, Message, Reasoning, ToolCall, ToolResult};
use serde::{Deserialize, Serialize};

macro_rules! id {
    ($name:ident) => {
        #[derive(
            Debug,
            Clone,
            Copy,
            Default,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl $name {
            pub const FIRST: Self = Self(0);
            pub fn get(self) -> u64 {
                self.0
            }
            pub fn following(self) -> Self {
                Self(self.0 + 1)
            }
        }

        impl From<u64> for $name {
            fn from(n: u64) -> Self {
                Self(n)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}
id!(ThreadId);
id!(TurnId);
id!(QueueId);
id!(CompactionId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelScope {
    Round,
    Turn,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleReason {
    AwaitingInput,
    TurnComplete,
    Shutdown,
}

/// How a turn stopped. `Interrupted` is recorded by the server when it finds a
/// turn that was still open after a restart; the agent itself only reports the
/// first three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingKind {
    Say,
    Interject,
}

/// Input accepted by a running thread but not yet committed to its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMessage {
    pub id: QueueId,
    pub kind: PendingKind,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsChange {
    /// A model switch applies both settings. None for reasoning on a
    /// switch means use the new provider's default.
    pub model: Option<String>,
    pub reasoning: Option<Reasoning>,
}

impl SettingsChange {
    pub fn model(name: impl Into<String>) -> Self {
        Self {
            model: Some(name.into()),
            ..Self::default()
        }
    }
    pub fn reasoning(level: Reasoning) -> Self {
        Self {
            reasoning: Some(level),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    Say { message: Message },
    Interject { message: Message },
    DropQueued { id: QueueId },
    Retry,
    Compact { instructions: String },
    Cancel { scope: CancelScope },
    Configure { settings: SettingsChange },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub thread: ThreadId,
    pub kind: EventKind,
}

impl Event {
    pub fn new(thread: ThreadId, kind: EventKind) -> Self {
        Self { thread, kind }
    }
}

/// Live status only. No child messages, tool output or configuration prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInstance {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub model: String,
    pub task: String,
    pub running: bool,
    pub queued: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    TurnStarted {
        turn: TurnId,
    },
    /// A model round requested reasoning, before any visible stream content.
    ReasoningRequested,
    Delta {
        delta: Delta,
    },
    Committed {
        content: Message,
    },
    QueueUpdated {
        pending: Vec<PendingMessage>,
    },
    QueueDropRejected {
        id: QueueId,
        reason: String,
    },
    SteerRejected {
        reason: String,
    },
    RetryRejected {
        reason: String,
    },
    TurnFinished {
        turn: TurnId,
        outcome: TurnOutcome,
    },
    CompactionStarted {
        id: CompactionId,
        automatic: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    CompactionEnded {
        id: CompactionId,
        outcome: CompactionOutcome,
    },
    ToolRequested {
        call: ToolCall,
    },
    ToolFinished(ToolResult),
    Configured {
        model: String,
        provider: String,
        #[serde(default)]
        context_window: Option<u32>,
        reasoning: Option<Reasoning>,
    },
    ConfigureFailed {
        reason: String,
    },
    /// Live state only. Waiting for children is part of the active turn.
    SubagentActivity {
        running: usize,
        waiting: bool,
        #[serde(default)]
        instances: Vec<SubagentInstance>,
    },
    ChildSpawned {
        child: ThreadId,
    },
    ChildSaid {
        child: ThreadId,
        text: String,
    },
    ChildStopped {
        child: ThreadId,
        error: Option<String>,
    },
    Failed {
        error: String,
    },
    Idle {
        reason: IdleReason,
    },
}

impl EventKind {
    /// The durable history item this event appends, when it has one.
    pub fn history_item(&self) -> Option<HistoryItem<()>> {
        match self {
            EventKind::Committed { content } => Some(HistoryItem::Message(content.clone())),
            EventKind::CompactionStarted {
                id,
                automatic,
                instructions,
            } => Some(HistoryItem::Compaction(CompactionRecord::Started {
                id: *id,
                automatic: *automatic,
                instructions: instructions.clone(),
            })),
            EventKind::CompactionEnded { id, outcome } => {
                Some(HistoryItem::Compaction(CompactionRecord::Ended {
                    id: *id,
                    outcome: outcome.clone(),
                }))
            }
            EventKind::Configured {
                model,
                provider,
                context_window,
                reasoning,
            } => Some(HistoryItem::Configured(ConfiguredEntry {
                provider: provider.clone(),
                model: model.clone(),
                context_window: *context_window,
                reasoning: *reasoning,
            })),
            _ => None,
        }
    }
}

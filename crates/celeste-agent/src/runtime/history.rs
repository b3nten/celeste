use super::{Checkpoint, CompactionId};
use celeste_core::{Message, Reasoning};
use serde::{Deserialize, Serialize};

/// One item in the durable conversation history: either a model-facing message
/// or a record of something that happened to the thread around it.
///
/// `Custom` lets a server or other consumer add its own entry kinds without
/// teaching `celeste-agent` about them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "data",
    rename_all = "snake_case",
    bound(serialize = "T: Serialize", deserialize = "T: Deserialize<'de>")
)]
pub enum HistoryItem<T = ()> {
    Message(Message),
    Compaction(CompactionRecord),
    Configured(ConfiguredEntry),
    Custom(T),
}

/// The ordered history of a conversation. Model requests use only the
/// `Message` items, while UIs and other consumers can render or persist every
/// item in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "T: Serialize", deserialize = "T: Deserialize<'de>"))]
pub struct History<T = ()> {
    #[serde(default)]
    pub items: Vec<HistoryItem<T>>,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl<T> History<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_items(items: Vec<HistoryItem<T>>) -> Self {
        Self { items }
    }

    pub fn from_messages(messages: impl IntoIterator<Item = Message>) -> Self {
        Self {
            items: messages.into_iter().map(HistoryItem::Message).collect(),
        }
    }

    pub fn push(&mut self, item: HistoryItem<T>) {
        self.items.push(item);
    }

    pub fn extend(&mut self, items: impl IntoIterator<Item = HistoryItem<T>>) {
        self.items.extend(items);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The pure model-facing message sequence, in transcript order.
    pub fn messages(&self) -> Vec<Message> {
        self.items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::Message(message) => Some(message.clone()),
                _ => None,
            })
            .collect()
    }

    /// The latest completed compaction, if any.
    pub fn latest_checkpoint(&self) -> Option<Checkpoint> {
        self.items.iter().rev().find_map(|item| match item {
            HistoryItem::Compaction(CompactionRecord::Ended {
                outcome:
                    CompactionOutcome::Completed {
                        summary,
                        covered_messages,
                        ..
                    },
                ..
            }) => Some(Checkpoint {
                summary: summary.clone(),
                covered_messages: *covered_messages,
            }),
            _ => None,
        })
    }

    /// The next unused compaction id, so a resumed writer never collides with
    /// one already in history.
    pub fn next_compaction_id(&self) -> CompactionId {
        let next = self
            .items
            .iter()
            .filter_map(|item| match item {
                HistoryItem::Compaction(CompactionRecord::Started { id, .. })
                | HistoryItem::Compaction(CompactionRecord::Ended { id, .. }) => Some(id.get()),
                _ => None,
            })
            .max()
            .map_or(0, |id| id.saturating_add(1));
        CompactionId(next)
    }
}

impl<T> History<T> {
    /// Add an agent-authored item to a history with a custom extension type.
    pub fn push_agent(&mut self, item: HistoryItem<()>) {
        match item {
            HistoryItem::Message(message) => self.push(HistoryItem::Message(message)),
            HistoryItem::Compaction(compaction) => self.push(HistoryItem::Compaction(compaction)),
            HistoryItem::Configured(configured) => self.push(HistoryItem::Configured(configured)),
            HistoryItem::Custom(()) => (),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum CompactionRecord {
    Started {
        id: CompactionId,
        automatic: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    Ended {
        id: CompactionId,
        outcome: CompactionOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum CompactionOutcome {
    Completed {
        summary: String,
        covered_messages: usize,
        estimated_tokens: u32,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfiguredEntry {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    pub reasoning: Option<Reasoning>,
}

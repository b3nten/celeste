use serde::{Deserialize, Serialize};

/// A piece of a model's reply as it arrives, before the message is committed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delta {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    /// A call's name is known; its arguments are still arriving.
    ToolCallStarted {
        id: String,
        name: String,
    },
    /// The call's arguments as they stand. A provider that streams a call
    /// piecewise gives a longer value each time, so a reader replaces what it
    /// had rather than appending to it.
    ToolCallArguments {
        id: String,
        arguments: serde_json::Value,
    },
}

impl Delta {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::Reasoning { text: text.into() }
    }
}

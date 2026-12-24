use crate::{EventKind, ModelConfig};
use celeste_core::{Message, Usage};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnTool {
    Read,
    Write,
    Edit,
    Bash,
    WebSearch,
    WebFetch,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    #[default]
    ReadOnly,
    WorkspaceWrite,
    Unsandboxed,
}

/// A per-turn grant, never a registered workspace or an implicit server default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceConfig {
    pub directory: PathBuf,
    #[serde(default)]
    pub sandbox: SandboxMode,
}

impl WorkspaceConfig {
    pub fn read_only(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            sandbox: SandboxMode::ReadOnly,
        }
    }
    pub fn writable(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            sandbox: SandboxMode::WorkspaceWrite,
        }
    }
    pub fn unsandboxed(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            sandbox: SandboxMode::Unsandboxed,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TurnLimits {
    /// Tool-enabled rounds before the runtime requests a final answer.
    pub max_rounds: Option<u32>,
    pub timeout_seconds: Option<u32>,
}

/// One agent invocation. Nothing is inherited from, or appended to, a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnRequest {
    pub model: ModelConfig,
    pub input: Message,
    pub system: Option<String>,
    #[serde(default)]
    pub history: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<TurnTool>,
    /// None grants no workspace access, even on a server with a configured root.
    pub workspace: Option<WorkspaceConfig>,
    #[serde(default)]
    pub limits: TurnLimits,
}

impl TurnRequest {
    pub fn new(model: ModelConfig, input: Message) -> Self {
        Self {
            model,
            input,
            system: None,
            history: vec![],
            tools: vec![],
            workspace: None,
            limits: TurnLimits::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnResult {
    pub answer: Message,
    /// Append these messages (including input and answer) to caller-owned history.
    pub messages: Vec<Message>,
    pub usage: Usage,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum TurnEvent {
    Event(EventKind),
    /// Authoritative messages were already streamed as Committed events.
    Completed(Usage),
    Error(String),
}

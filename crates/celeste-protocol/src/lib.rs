pub mod http;
mod turn;
pub mod voice;
pub use turn::*;

pub use celeste_agent::{
    CancelScope, Checkpoint, Command, CompactionId, CompactionOutcome, CompactionRecord,
    ConfiguredEntry, Event, EventKind, History, HistoryItem, IdleReason, PendingKind,
    PendingMessage, QueueId, SettingsChange, SubagentInstance, ThreadId, TurnId, TurnOutcome,
};
use celeste_core::{Message, Part, Reasoning, ToolCall};
pub use celeste_providers::ProviderId;
use serde::{Deserialize, Serialize};
use std::{fmt, path::PathBuf};

pub const VERSION: u32 = 15;
pub const ENDPOINT_FILE: &str = "storage/server.ron";
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Aggregate raw attachment bytes in a single user input, before base64
/// encoding. History is subject to the frame limit, not this budget.
pub const MAX_INPUT: usize = 8 * 1024 * 1024;

/// Lightweight structural and size validation shared by live and ephemeral
/// user input: a nonempty user message carrying at most 8 MiB of aggregate raw
/// attachment payload. Text and encoded frame size are bounded separately by
/// the transport frame limit. Capability validation (media type, model
/// modalities) is left to the provider, which knows what the selected model
/// accepts.
pub fn validate_input(input: &Message) -> Result<(), String> {
    if !input.is_user_input() {
        return Err("input must be a nonempty user message".into());
    }
    let attachments = input
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::Attachment(file) => Some(file.data.len()),
            _ => None,
        })
        .fold(0usize, usize::saturating_add);
    if attachments > MAX_INPUT {
        return Err("input exceeds the 8 MiB budget".into());
    }
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

pub fn config_dir() -> Option<PathBuf> {
    let var = |key| {
        std::env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    var("XDG_CONFIG_HOME")
        .or_else(|| if cfg!(windows) { var("APPDATA") } else { None })
        .or_else(|| var("HOME").map(|path| path.join(".config")))
        .map(|path| path.join("celeste"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub id: u64,
    pub name: String,
    pub directory: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: u64,
    pub workspace_id: u64,
    pub main_thread_id: Option<ThreadId>,
    pub title: String,
    pub auto_approve: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ThreadInfo {
    pub id: ThreadId,
    pub session_id: u64,
    pub title: String,
    pub parent_thread_id: Option<ThreadId>,
    pub fork_point: usize,
    pub options: SessionOptions,
}

/// A provider and model together with its own reasoning preference.
/// None means provider default, never another model's reasoning.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelConfig {
    pub provider: String,
    pub model: String,
    pub reasoning: Option<Reasoning>,
}

impl ModelConfig {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            reasoning: None,
        }
    }

    pub fn with_reasoning(mut self, reasoning: Reasoning) -> Self {
        self.reasoning = Some(reasoning);
        self
    }
    pub fn same_model(&self, other: &Self) -> bool {
        self.provider == other.provider && self.model == other.model
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Preferences {
    pub model: Option<ModelConfig>,
    pub worker: Option<ModelConfig>,
    pub favourites: Vec<ModelConfig>,
}

/// Mutate one setting at a time, so two clients needn't rewrite each other's defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "setting", content = "value", rename_all = "snake_case")]
pub enum PreferenceChange {
    Model(ModelConfig),
    Worker(Option<ModelConfig>),
    Favourite(ModelConfig),
    Unfavourite(ModelConfig),
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionOptions {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    pub system: Option<String>,
    pub reasoning: Option<Reasoning>,
    /// Explicit and independent. Older threads, including those with a legacy
    /// subagent name list, deserialize with delegation disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<ModelConfig>,
}

impl SessionOptions {
    pub fn main_model(&self) -> ModelConfig {
        ModelConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            reasoning: self.reasoning,
        }
    }
    pub fn set_main_model(&mut self, config: ModelConfig) {
        self.provider = config.provider;
        self.model = config.model;
        self.reasoning = config.reasoning;
        self.context_window = None;
    }
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        ModelConfig::new(provider, model).into()
    }
}

// Keep the existing flat session wire and storage format.
impl From<ModelConfig> for SessionOptions {
    fn from(config: ModelConfig) -> Self {
        Self {
            provider: config.provider,
            model: config.model,
            context_window: None,
            system: None,
            reasoning: config.reasoning,
            worker: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StatusId(pub u64);

impl StatusId {
    pub fn get(self) -> u64 {
        self.0
    }
}

impl From<u64> for StatusId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

impl fmt::Display for StatusId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Server-owned history records that `celeste-agent` does not need to know
/// about. They ride alongside agent items through the same ordered history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ServerExtension {
    Status(StatusRecord),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum StatusRecord {
    Requested { id: StatusId },
    Received { id: StatusId, report: StatusReport },
    Failed { id: StatusId, error: String },
}

pub type ServerItem = HistoryItem<ServerExtension>;
pub type ServerHistory = History<ServerExtension>;

pub fn next_status_id(history: &ServerHistory) -> StatusId {
    let next = history
        .items
        .iter()
        .filter_map(|item| match item {
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested { id }))
            | HistoryItem::Custom(ServerExtension::Status(StatusRecord::Received { id, .. }))
            | HistoryItem::Custom(ServerExtension::Status(StatusRecord::Failed { id, .. })) => {
                Some(id.get())
            }
            _ => None,
        })
        .max()
        .map_or(0, |id| id.saturating_add(1));
    StatusId(next)
}

/// Durable lifecycle state for the latest turn, kept outside the transcript.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnStatus {
    #[serde(default)]
    pub active: Option<TurnId>,
    #[serde(default)]
    pub last_outcome: Option<TurnOutcome>,
}

impl TurnStatus {
    pub fn retryable(&self) -> bool {
        self.active.is_none()
            && matches!(
                self.last_outcome,
                Some(TurnOutcome::Cancelled | TurnOutcome::Failed | TurnOutcome::Interrupted)
            )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionSnapshot {
    pub id: ThreadId,
    pub options: SessionOptions,
    #[serde(default)]
    pub history: ServerHistory,
    #[serde(default)]
    pub turn: TurnStatus,
    /// Accepted input that has not reached the history yet. This is live state:
    /// it is not persisted and is empty after a restart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingMessage>,
}

impl SessionSnapshot {
    pub fn messages(&self) -> Vec<Message> {
        self.history.messages()
    }

    pub fn checkpoint(&self) -> Option<Checkpoint> {
        self.history.latest_checkpoint()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusReport {
    pub summary: String,
    pub completed: Vec<String>,
    pub in_progress: Vec<String>,
    pub blockers: Vec<String>,
    pub next_steps: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    /// Default picker: only models suitable for an agent.
    pub models: Vec<String>,
    /// The full catalog remains accessible for completion-only and manual choices.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub details: std::collections::BTreeMap<String, ModelDetails>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelDetails {
    pub context: Option<u32>,
    pub max_output: Option<u32>,
    pub text: Option<bool>,
    pub reasoning: Option<bool>,
    pub tools: Option<bool>,
    pub image: bool,
    pub pdf: bool,
    pub deprecated: bool,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub toggle: bool,
    #[serde(default)]
    pub budget: bool,
}
impl ModelDetails {
    /// Preserve manual controls when the catalog does not indicate supported levels.
    pub fn allows(&self, level: Reasoning) -> bool {
        if self.reasoning == Some(false) {
            return level == Reasoning::Off;
        }
        if self.efforts.is_empty() && !self.toggle && !self.budget {
            return true;
        }
        let has = |name: &str| self.efforts.iter().any(|s| s == name);
        match level {
            Reasoning::Off => self.toggle || has("none"),
            Reasoning::Low => has("low"),
            Reasoning::Medium => has("medium"),
            Reasoning::High => has("high") || (self.toggle && self.efforts.is_empty()),
            Reasoning::Max => has("xhigh") || has("max"),
            Reasoning::Budget(_) => self.budget,
        }
    }
    pub fn hint(&self) -> String {
        let mut features = vec![];
        if let Some(n) = self.context {
            features.push(format!("{}k", n / 1000));
        }
        if self.tools == Some(true) {
            features.push("tools".into());
        }
        if self.reasoning == Some(true) {
            features.push("reasoning".into());
        }
        if self.image {
            features.push("vision".into());
        }
        if self.pdf {
            features.push("PDF".into());
        }
        if self.deprecated {
            features.push("deprecated".into());
        }
        features.join(" · ")
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRegistration {
    pub id: ProviderId,
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Approval {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    pub call: ToolCall,
    /// Why automatic review asked for a person, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Allow,
    Ask,
    Deny,
}

/// Transient progress from the automatic reviewer. The model never sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ReviewEvent {
    Started {
        call_id: String,
        tool: String,
        gate_reason: String,
    },
    Finished {
        call_id: String,
        tool: String,
        decision: ReviewDecision,
        reason: String,
    },
    Failed {
        call_id: String,
        tool: String,
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ServerEvent {
    Agent(Event),
    WorkerWarning(String),
    Item(ServerItem),
    Approval(Approval),
    Review(ReviewEvent),
    Settled(u64),
    SessionUpdated(SessionInfo),
    ThreadUpdated(ThreadInfo),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ClientCommand {
    Agent(Command),
    Decide { id: u64, allow: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_binds_both_challenges_and_roles() {
        let endpoint = Endpoint {
            port: 1,
            token: "a".repeat(64),
        };
        let first = "1".repeat(64);
        let second = "2".repeat(64);
        let handshake = http::Handshake::new(&endpoint, &first, &second).unwrap();
        let reversed = http::Handshake::new(&endpoint, &second, &first).unwrap();
        assert_ne!(handshake.client, reversed.client);
        assert_ne!(handshake.server, reversed.server);
        assert_ne!(
            handshake.client.trim_start_matches("Bearer "),
            handshake.server
        );
        assert!(http::Handshake::new(&endpoint, "", &second).is_none());
    }

    #[test]
    fn registrations_accept_only_supported_providers_even_without_credentials() {
        for id in ProviderId::ALL {
            let registration = ProviderRegistration { id, api_key: None };
            let wire = serde_json::to_value(registration).unwrap();
            assert_eq!(wire["id"], id.id());
            assert_eq!(
                serde_json::from_value::<ProviderRegistration>(wire)
                    .unwrap()
                    .id,
                id
            );
        }
        for key in [None, Some("secret")] {
            let wire = serde_json::json!({"id":"catalog-only", "api_key":key});
            assert!(serde_json::from_value::<ProviderRegistration>(wire).is_err());
        }
    }

    #[test]
    fn snapshots_without_histories_still_decode() {
        let options = SessionOptions::new("scripted", "model");
        let snapshot: SessionSnapshot = serde_json::from_value(serde_json::json!({
            "id": 1, "options": options
        }))
        .unwrap();
        assert_eq!(snapshot.checkpoint(), None);
        assert!(snapshot.history.is_empty());
        assert_eq!(snapshot.turn, TurnStatus::default());
        let start: http::Snapshot = serde_json::from_value(serde_json::json!({
            "type": "start", "id": 1, "options": options, "count": 0
        }))
        .unwrap();
        assert!(matches!(
            start,
            http::Snapshot::Start {
                turn: TurnStatus {
                    active: None,
                    last_outcome: None,
                },
                ..
            }
        ));
    }

    #[test]
    fn history_items_round_trip_in_order() {
        let compaction = CompactionId(1);
        let status = StatusId(2);
        let items = vec![
            ServerItem::Message(Message::user("hi")),
            ServerItem::Configured(ConfiguredEntry {
                provider: "deepseek".into(),
                model: "deepseek-flash".into(),
                context_window: Some(64_000),
                reasoning: Some(Reasoning::Budget(1024)),
            }),
            ServerItem::Compaction(CompactionRecord::Started {
                id: compaction,
                automatic: false,
                instructions: Some("Keep dates".into()),
            }),
            ServerItem::Compaction(CompactionRecord::Ended {
                id: compaction,
                outcome: CompactionOutcome::Completed {
                    summary: "Done".into(),
                    covered_messages: 3,
                    estimated_tokens: 900,
                },
            }),
            ServerItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status,
            })),
            ServerItem::Custom(ServerExtension::Status(StatusRecord::Received {
                id: status,
                report: StatusReport {
                    summary: "Done".into(),
                    completed: vec!["Built".into()],
                    in_progress: vec![],
                    blockers: vec![],
                    next_steps: vec![],
                },
            })),
        ];
        let snapshot = SessionSnapshot {
            id: ThreadId::FIRST,
            options: SessionOptions::new("scripted", "model"),
            history: History::from_items(items.clone()),
            turn: TurnStatus {
                active: None,
                last_outcome: Some(TurnOutcome::Cancelled),
            },
            pending: vec![],
        };
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["history"]["items"][0]["kind"], "message");
        assert_eq!(json["history"]["items"][1]["kind"], "configured");
        assert_eq!(json["history"]["items"][2]["kind"], "compaction");
        let decoded: SessionSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.history.items, items);
        assert_eq!(
            decoded.checkpoint(),
            Some(Checkpoint {
                summary: "Done".into(),
                covered_messages: 3,
            })
        );
        assert_eq!(decoded.messages(), vec![Message::user("hi")]);
        assert_eq!(decoded.turn.last_outcome, Some(TurnOutcome::Cancelled));
        assert!(decoded.turn.retryable());
        assert!(
            !TurnStatus {
                active: Some(TurnId(1)),
                last_outcome: Some(TurnOutcome::Cancelled),
            }
            .retryable()
        );
        assert!(
            TurnStatus {
                active: None,
                last_outcome: Some(TurnOutcome::Interrupted),
            }
            .retryable()
        );
    }

    #[test]
    fn turn_status_and_pending_messages_round_trip() {
        let pending = PendingMessage {
            id: QueueId(4),
            kind: PendingKind::Interject,
            text: "change course".into(),
        };
        let turn = TurnStatus {
            active: Some(TurnId(7)),
            last_outcome: Some(TurnOutcome::Cancelled),
        };
        let json = serde_json::to_value((&turn, &pending)).unwrap();
        assert_eq!(
            json[0],
            serde_json::json!({"active": 7, "last_outcome": "cancelled"})
        );
        assert_eq!(json[1]["kind"], "interject");
        let decoded: (TurnStatus, PendingMessage) = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.0, turn);
        assert_eq!(decoded.1, pending);
    }

    #[test]
    fn session_updates_require_an_explicit_boolean() {
        for enabled in [true, false] {
            let update = http::UpdateSession {
                auto_approve: enabled,
            };
            let json = serde_json::to_value(update).unwrap();
            assert_eq!(json, serde_json::json!({"auto_approve": enabled}));
            let decoded: http::UpdateSession = serde_json::from_value(json).unwrap();
            assert_eq!(decoded.auto_approve, enabled);
        }
        for invalid in [
            r#"{}"#,
            r#"{"mode":"auto-approve"}"#,
            r#"{"mode":"readonly","auto_approve":true}"#,
            r#"{"auto_approve":"true"}"#,
            r#"{"auto_approve":1}"#,
        ] {
            assert!(serde_json::from_str::<http::UpdateSession>(invalid).is_err());
        }
    }

    #[test]
    fn review_messages_round_trip_with_reasons() {
        let event = ServerEvent::Review(ReviewEvent::Finished {
            call_id: "c1".into(),
            tool: "write".into(),
            decision: ReviewDecision::Ask,
            reason: "outside the workspace".into(),
        });
        let bytes = serde_json::to_vec(&event).unwrap();
        assert_eq!(
            serde_json::from_slice::<ServerEvent>(&bytes).unwrap(),
            event
        );
        let approval = Approval {
            subagent: None,
            id: 3,
            call: ToolCall::new("c1", "write", serde_json::json!({})),
            reason: Some("outside the workspace".into()),
        };
        let bytes = serde_json::to_vec(&ServerEvent::Approval(approval)).unwrap();
        match serde_json::from_slice::<ServerEvent>(&bytes).unwrap() {
            ServerEvent::Approval(approval) => {
                assert_eq!(approval.reason.as_deref(), Some("outside the workspace"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn say_and_interject_carry_messages_on_the_wire() {
        let command = Command::Say {
            message: Message::user("hello"),
        };
        let wire = serde_json::to_value(&command).unwrap();
        assert_eq!(wire["kind"], "say");
        assert_eq!(wire["message"]["role"], "user");
        assert!(wire.get("text").is_none());
        assert_eq!(serde_json::from_value::<Command>(wire).unwrap(), command);
        assert!(
            serde_json::from_value::<Command>(serde_json::json!({
                "kind": "say", "text": "legacy"
            }))
            .is_err()
        );
        let command = Command::Interject {
            message: Message::user("steer"),
        };
        let bytes = serde_json::to_vec(&command).unwrap();
        assert_eq!(serde_json::from_slice::<Command>(&bytes).unwrap(), command);
    }

    #[test]
    fn input_validation_uses_structure_and_budget_without_capability_checks() {
        use celeste_core::{Attachment, Role};
        let file =
            |bytes: usize| Attachment::new("file.bin", "application/x-unknown", vec![0; bytes]);
        assert!(validate_input(&Message::user("hi")).is_ok());
        assert!(validate_input(&Message::new(Role::User, vec![]).with_attachment(file(1))).is_ok());
        assert!(validate_input(&Message::assistant("hi")).is_err());
        assert!(validate_input(&Message::user("   ")).is_err());
        let mut report = Message::user("child");
        report.subagent_report = true;
        assert!(validate_input(&report).is_err());
        let tool = Message::new(
            Role::User,
            vec![Part::ToolCall(celeste_core::ToolCall::new(
                "c",
                "read",
                serde_json::json!({}),
            ))],
        );
        assert!(validate_input(&tool).is_err());
        let limit = Message::new(
            Role::User,
            vec![Part::text("describe"), Part::Attachment(file(MAX_INPUT))],
        );
        assert!(validate_input(&limit).is_ok());
        let over = Message::new(Role::User, vec![Part::Attachment(file(MAX_INPUT + 1))]);
        let error = validate_input(&over).unwrap_err();
        assert!(
            error.contains("8 MiB") && error.contains("budget"),
            "{error}"
        );
    }

    #[test]
    fn approval_messages_round_trip_without_changing_arguments() {
        let call = ToolCall::new("request", "read", serde_json::json!({"path": "notes"}));
        let event = ServerEvent::Approval(Approval {
            subagent: None,
            id: 12,
            call,
            reason: None,
        });
        let bytes = serde_json::to_vec(&event).unwrap();
        assert_eq!(
            serde_json::from_slice::<ServerEvent>(&bytes).unwrap(),
            event
        );
        let decision = ClientCommand::Decide {
            id: 12,
            allow: false,
        };
        let bytes = serde_json::to_vec(&decision).unwrap();
        assert_eq!(
            serde_json::from_slice::<ClientCommand>(&bytes).unwrap(),
            decision
        );
    }
}

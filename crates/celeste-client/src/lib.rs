//! Authenticated loopback client. `Client::local()?.model(provider, name)` is
//! a normal `celeste_core::Model`; it never needs the provider's API key.
mod assistant;
mod connection;
mod live;
mod turn;
mod voice;

pub use assistant::{
    Assistant, AssistantBuilder, AssistantEvent, AssistantEvents, AssistantHandle,
};
#[cfg(feature = "audio")]
pub use assistant::{AudioHandle, AudioOptions};
use async_trait::async_trait;
#[cfg(feature = "audio")]
pub use celeste_audio::Mode as AudioMode;
pub use celeste_core::Reasoning;
use celeste_core::{CompletionRequest, CompletionStream, Model, ModelError, ModelSpec, StreamItem};
pub use celeste_protocol::voice::{RealtimeOptions, ServerTool};
pub use celeste_protocol::{
    Approval, CancelScope, Checkpoint, ClientCommand, Command, CompactionId, CompactionOutcome,
    CompactionRecord, ConfiguredEntry, Endpoint, Event, EventKind, History, HistoryItem,
    IdleReason, MAX_INPUT, ModelConfig, PendingKind, PendingMessage, PreferenceChange, Preferences,
    ProviderId, ProviderInfo, ProviderRegistration, QueueId, ReviewDecision, ReviewEvent,
    SandboxMode, ServerEvent, ServerExtension, ServerHistory, ServerItem, SessionInfo,
    SessionOptions, SessionSnapshot, SettingsChange, StatusId, StatusRecord, StatusReport,
    SubagentInstance, ThreadId, ThreadInfo, TurnId, TurnLimits, TurnOutcome, TurnRequest,
    TurnResult, TurnStatus, TurnTool, WorkspaceConfig, WorkspaceInfo, http::Completion,
};
use celeste_protocol::{ENDPOINT_FILE, http::*};
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::BodyExt;
use hyper::Method;
pub use live::Session;
use serde::{Serialize, de::DeserializeOwned};
use std::{io, path::Path};
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    io::StreamReader,
};
pub use turn::TurnStream;
pub use voice::{RealtimeState, Voice, VoiceEvent, VoiceReceiver, VoiceSender};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("celeste connection: {0}")]
    Io(#[from] io::Error),
    #[error("server: {0}")]
    Server(String),
    #[error("unexpected celeste server reply")]
    Protocol,
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone)]
pub struct Client(Endpoint);
impl Client {
    pub fn new(endpoint: Endpoint) -> Self {
        Self(endpoint)
    }

    pub fn local() -> Result<Self> {
        let dir = celeste_protocol::config_dir()
            .ok_or_else(|| io::Error::other("no celeste config directory"))?;
        Self::local_in(dir)
    }

    pub fn local_in(dir: impl AsRef<Path>) -> Result<Self> {
        let file = std::fs::File::open(dir.as_ref().join(ENDPOINT_FILE))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if file.metadata()?.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::other("celeste endpoint file must be owner-only").into());
            }
        }
        Ok(Self(ron::de::from_reader(file).map_err(io::Error::other)?))
    }

    pub fn model(&self, provider: impl Into<String>, name: impl Into<String>) -> RemoteModel {
        RemoteModel {
            client: self.clone(),
            spec: ModelSpec::new(name, provider),
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.request_json(Method::GET, path, vec![]).await
    }

    async fn request_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Vec<u8>,
    ) -> Result<T> {
        let reply = self.request(method, path, body).await?;
        serde_json::from_slice(&reply.bytes().await?).map_err(|_| Error::Protocol)
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: impl Serialize,
    ) -> Result<T> {
        self.request_json(method, path, encode(&body)?).await
    }

    pub async fn workspaces(&self) -> Result<Vec<WorkspaceInfo>> {
        self.get(WORKSPACES).await
    }

    pub async fn create_workspace(&self, directory: impl AsRef<Path>) -> Result<WorkspaceInfo> {
        self.json(
            Method::POST,
            WORKSPACES,
            CreateWorkspace {
                directory: directory.as_ref().to_owned(),
            },
        )
        .await
    }

    pub async fn sessions(&self, workspace_id: u64) -> Result<Vec<SessionInfo>> {
        self.get(&format!("{WORKSPACES}/{workspace_id}/sessions"))
            .await
    }

    pub async fn create_session(&self, workspace_id: u64, title: &str) -> Result<SessionInfo> {
        self.json(
            Method::POST,
            &format!("{WORKSPACES}/{workspace_id}/sessions"),
            CreateSession {
                title: title.into(),
            },
        )
        .await
    }

    pub async fn delete_session(&self, session_id: u64) -> Result<()> {
        self.request_json(Method::DELETE, &format!("{SESSIONS}/{session_id}"), vec![])
            .await
    }

    pub async fn set_auto_approve(&self, session_id: u64, enabled: bool) -> Result<SessionInfo> {
        self.json(
            Method::PATCH,
            &format!("{SESSIONS}/{session_id}"),
            UpdateSession {
                auto_approve: enabled,
            },
        )
        .await
    }

    pub async fn set_title(&self, session_id: u64, title: &str) -> Result<SessionInfo> {
        self.json(
            Method::PUT,
            &format!("{SESSIONS}/{session_id}/title"),
            SetTitle {
                title: title.into(),
            },
        )
        .await
    }

    pub async fn threads(&self, session_id: u64) -> Result<Vec<ThreadInfo>> {
        self.get(&format!("{SESSIONS}/{session_id}/threads")).await
    }

    pub async fn stop_worker(&self, id: ThreadId, name: &str) -> Result<()> {
        self.json(Method::POST, &format!("{THREADS}/{id}/workers/stop"), name)
            .await
    }

    pub async fn preferences(&self) -> Result<Preferences> {
        self.get(PREFERENCES).await
    }

    pub async fn update_preferences(&self, change: PreferenceChange) -> Result<Preferences> {
        self.json(Method::PATCH, PREFERENCES, change).await
    }

    pub async fn set_worker(
        &self,
        id: ThreadId,
        worker: Option<ModelConfig>,
    ) -> Result<ThreadInfo> {
        self.json(
            Method::PUT,
            &format!("{THREADS}/{id}/worker"),
            SetWorker { worker },
        )
        .await
    }

    pub async fn set_thread_title(&self, id: ThreadId, title: &str) -> Result<ThreadInfo> {
        self.json(
            Method::PUT,
            &format!("{THREADS}/{id}/title"),
            SetTitle {
                title: title.into(),
            },
        )
        .await
    }

    pub async fn delete_thread(&self, id: ThreadId) -> Result<SessionInfo> {
        self.request_json(Method::DELETE, &format!("{THREADS}/{id}"), vec![])
            .await
    }

    pub async fn promote_thread(&self, id: ThreadId) -> Result<SessionInfo> {
        self.request_json(Method::POST, &format!("{THREADS}/{id}/promote"), vec![])
            .await
    }

    pub async fn fork_thread(&self, id: ThreadId) -> Result<ThreadInfo> {
        self.request_json(Method::POST, &format!("{THREADS}/{id}/fork"), vec![])
            .await
    }

    pub async fn status(&self, id: ThreadId) -> Result<StatusReport> {
        self.request_json(Method::POST, &format!("{THREADS}/{id}/status"), vec![])
            .await
    }

    pub async fn providers(&self) -> Result<Vec<ProviderInfo>> {
        self.get(PROVIDERS).await
    }

    pub async fn add_provider(&self, registration: ProviderRegistration) -> Result<ProviderInfo> {
        self.json(Method::POST, PROVIDERS, registration).await
    }

    pub async fn validate_model(&self, provider: &str, model: &str) -> Result<()> {
        self.json(
            Method::POST,
            VALIDATE_MODEL,
            ValidateModel {
                provider: provider.into(),
                model: model.into(),
            },
        )
        .await
    }

    pub async fn list(&self) -> Result<Vec<ThreadId>> {
        self.get(THREADS).await
    }

    /// Start a persistent conversation using a model or full session options.
    pub async fn session(&self, options: impl Into<SessionOptions>) -> Result<Session> {
        self.open_session(Open::Create {
            session_id: None,
            options: options.into(),
        })
        .await
    }

    /// Backwards-compatible alias for [`Client::session`].
    pub async fn create(&self, options: SessionOptions) -> Result<Session> {
        self.session(options).await
    }

    pub async fn create_thread(&self, session_id: u64, options: SessionOptions) -> Result<Session> {
        self.open_session(Open::Create {
            session_id: Some(session_id),
            options,
        })
        .await
    }

    pub async fn attach(&self, id: ThreadId) -> Result<Session> {
        self.open_session(Open::Attach { id }).await
    }
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| Error::Protocol)
}

#[derive(Clone)]
pub struct RemoteModel {
    client: Client,
    spec: ModelSpec,
}
fn remote_error(error: Error) -> ModelError {
    ModelError::provider("celeste", error.to_string())
}

#[async_trait]
impl Model for RemoteModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }
    async fn stream(&self, request: &CompletionRequest) -> celeste_core::Result<CompletionStream> {
        self.client
            .completion(Completion {
                provider: self.spec.provider.clone(),
                model: self.spec.name.clone(),
                request: request.clone(),
            })
            .await
            .map_err(remote_error)
    }
}

impl Client {
    /// Stream a single inference. The caller, not the server, handles any tool calls.
    pub async fn completion(&self, request: Completion) -> Result<CompletionStream> {
        let reply = self
            .request(Method::POST, COMPLETIONS, encode(&request)?)
            .await?;
        let reader = StreamReader::new(
            reply
                .response
                .into_body()
                .into_data_stream()
                .map_err(io::Error::other),
        );
        let mut lines = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_RECORD));
        let driver = reply.driver;
        Ok(CompletionStream::new(async_stream::try_stream! {
            let _driver = driver;
            let mut data = String::new();
            loop {
                let line = lines.next().await.ok_or_else(|| remote_error(Error::Protocol))?
                    .map_err(|e| remote_error(io::Error::other(e).into()))?;
                if let Some(value) = line.strip_prefix("data:") {
                    if data.len() + value.len() > MAX_RECORD {
                        Err(remote_error(Error::Protocol))?;
                    }
                    data.push_str(value);
                    data.push('\n');
                } else if line.is_empty() && !data.is_empty() {
                    let event = serde_json::from_str(&data).map_err(|_| remote_error(Error::Protocol))?;
                    data.clear();
                    match event {
                        CompletionEvent::Delta(delta) => yield StreamItem::Delta(delta),
                        CompletionEvent::Completed(message) => {
                            yield StreamItem::End(message);
                            break;
                        }
                        CompletionEvent::Error(error) => Err(remote_error(Error::Server(error)))?,
                    }
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests;

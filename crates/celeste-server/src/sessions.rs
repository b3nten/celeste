use crate::{
    Server,
    approval::{ApprovalRequest, Reviewed},
    context, instructions,
    review::{ModelReviewer, REVIEW_TIMEOUT, ReviewSetup, ReviewThread, Reviewer},
    server::Resolver,
    store::Store,
    title,
    worker::{self, ChildContext},
    workspace::WorkspaceTools,
};
use celeste_agent::{
    Agent, Event, EventKind, HistoryItem, IdleReason, ThreadHandle, ThreadId, TurnLimits,
};
use celeste_core::{Delta, Model, ModelSource, Role, repair};
use celeste_protocol::{
    Approval, ClientCommand, CompactionId, CompactionOutcome, CompactionRecord, ModelConfig,
    PreferenceChange, Preferences, ServerEvent, ServerExtension, ServerHistory, ServerItem,
    SessionInfo, SessionOptions, SessionSnapshot, StatusId, StatusRecord, StatusReport, ThreadInfo,
    TurnOutcome, TurnStatus, WorkspaceInfo,
};
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc},
    task::{JoinHandle, spawn_blocking},
    time::sleep,
};

const DETACHED_TIMEOUT: Duration = Duration::from_secs(60);
type Threads = Mutex<HashMap<ThreadId, Live>>;
type Events = broadcast::Sender<Arc<ServerEvent>>;

pub(crate) struct Sessions {
    pub server: Server,
    pub store: Arc<Store>,
    live: Arc<Threads>,
}

pub(crate) struct Attachment {
    pub active: bool,
    pub snapshot: SessionSnapshot,
    pub commands: mpsc::UnboundedSender<ClientCommand>,
    pub events: broadcast::Receiver<Arc<ServerEvent>>,
    pub pending: Vec<Approval>,
    pub preview: Vec<ServerEvent>,
}

struct Live {
    supervisor: celeste_agent::Supervisor,
    session_id: u64,
    state: Arc<Mutex<State>>,
    commands: mpsc::UnboundedSender<ClientCommand>,
    pump: JoinHandle<()>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

/// Uncommitted output only. Coalesce tokens rather than retaining every event.
#[derive(Default)]
struct Preview {
    subagents: Option<EventKind>,
    reasoning_requested: bool,
    reasoning: String,
    text: String,
}

impl Preview {
    fn update(&mut self, kind: &EventKind) {
        match kind {
            EventKind::ReasoningRequested => self.reasoning_requested = true,
            EventKind::Delta { delta } => match delta {
                Delta::Text { text } => self.text.push_str(text),
                Delta::Reasoning { text } => self.reasoning.push_str(text),
                _ => {}
            },
            EventKind::SubagentActivity { instances, .. } => {
                self.subagents = (!instances.is_empty()).then(|| kind.clone());
            }
            EventKind::Committed { .. }
            | EventKind::TurnStarted { .. }
            | EventKind::TurnFinished { .. }
            | EventKind::Idle { .. } => {
                *self = Self {
                    subagents: self.subagents.take(),
                    ..Self::default()
                };
            }
            _ => {}
        }
    }

    fn replay(&self, id: ThreadId) -> Vec<ServerEvent> {
        let mut events = Vec::new();
        let mut push = |kind| events.push(ServerEvent::Agent(Event::new(id, kind)));
        if let Some(activity) = &self.subagents {
            push(activity.clone());
        }
        if self.reasoning_requested {
            push(EventKind::ReasoningRequested);
        }
        if !self.reasoning.is_empty() {
            push(EventKind::Delta {
                delta: Delta::reasoning(&self.reasoning),
            });
        }
        if !self.text.is_empty() {
            push(EventKind::Delta {
                delta: Delta::text(&self.text),
            });
        }
        events
    }
}

struct State {
    worker_warning: Option<String>,
    active: bool,
    preview: Preview,
    auto_approve: Arc<AtomicBool>,
    titles: Option<Titles>,
    snapshot: SessionSnapshot,
    events: Events,
    pending: HashMap<u64, ApprovalRequest>,
    /// Serializes history appends from the agent pump and server paths such
    /// as `/status`, so snapshot order always matches stored order.
    writes: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone)]
struct ModelIdentity {
    provider: String,
    model: String,
}

struct Models {
    provider: Mutex<String>,
    identity: Arc<Mutex<ModelIdentity>>,
    resolve: Arc<Resolver>,
}

impl ModelSource for Models {
    fn resolve(&self, name: &str) -> celeste_core::Result<Arc<dyn Model>> {
        let mut current = self.provider.lock().unwrap();
        let (provider, model) = match name.split_once(':') {
            Some((provider, model)) => (provider.to_owned(), model.to_owned()),
            None => (current.clone(), name.to_owned()),
        };
        let resolved = crate::server::require_agent((self.resolve)(&provider, &model)?)?;
        *self.identity.lock().unwrap() = ModelIdentity {
            provider: provider.clone(),
            model,
        };
        *current = provider;
        Ok(resolved)
    }
}

impl Sessions {
    pub fn new(server: Server) -> io::Result<Self> {
        Ok(Self {
            store: server.registry.store.clone(),
            server,
            live: Arc::default(),
        })
    }

    pub fn list(&self) -> io::Result<Vec<ThreadId>> {
        self.store.list()
    }

    pub fn create_workspace(&self, directory: &Path) -> io::Result<WorkspaceInfo> {
        let workspace = self.server.workspace(directory, true)?;
        self.store.create_workspace(workspace.path())
    }

    pub fn delete_session(&self, id: u64) -> io::Result<()> {
        // Exclude new attaches while checking for other clients and evicting
        // detached threads that are still within their idle timeout.
        let mut live = self.live.lock().unwrap();
        if live
            .values()
            .any(|thread| thread.session_id == id && thread.in_use())
        {
            return Err(io::Error::other(
                "Session is still open. Close it and try again.",
            ));
        }
        self.store.delete_session(id)?;
        live.retain(|_, thread| thread.session_id != id);
        Ok(())
    }

    pub fn set_auto_approve(&self, id: u64, enabled: bool) -> io::Result<SessionInfo> {
        let live = self.live.lock().unwrap();
        let session = self.store.set_auto_approve(id, enabled)?;
        broadcast_update(&live, &session);
        Ok(session)
    }

    pub fn set_title(&self, id: u64, title: &str) -> io::Result<SessionInfo> {
        let live = self.live.lock().unwrap();
        let session = self.store.update_title(id, title)?;
        broadcast_update(&live, &session);
        if let Some(main) = session.main_thread_id {
            broadcast_thread(&live, &self.store.thread(main)?, true);
        }
        Ok(session)
    }

    pub fn set_thread_title(&self, id: ThreadId, title: &str) -> io::Result<ThreadInfo> {
        let live = self.live.lock().unwrap();
        let thread = self.store.update_thread_title(id, title)?;
        broadcast_title(&self.store, &live, &thread, true)?;
        Ok(thread)
    }

    pub fn promote_thread(&self, id: ThreadId) -> io::Result<SessionInfo> {
        let live = self.live.lock().unwrap();
        let session = self.store.promote_thread(id)?;
        broadcast_update(&live, &session);
        Ok(session)
    }

    /// Record the start of a `/status` request and give it an id the matching
    /// completion or failure record can name.
    pub(crate) async fn status_requested(&self, id: ThreadId) -> io::Result<StatusId> {
        let live = self
            .live
            .lock()
            .unwrap()
            .get(&id)
            .map(|thread| thread.state.clone());
        if let Some(state) = live {
            let writes = state.lock().unwrap().writes.clone();
            let _guard = writes.lock().await;
            let status_id = celeste_protocol::next_status_id(&state.lock().unwrap().snapshot.history);
            let item = ServerItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status_id,
            }));
            let store = self.store.clone();
            let saved = item.clone();
            tokio::task::spawn_blocking(move || store.save(id, None, None, &[saved])).await??;
            state.lock().unwrap().publish_item(item);
            Ok(status_id)
        } else {
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || {
                let snapshot = store.load(id)?;
                let status_id = celeste_protocol::next_status_id(&snapshot.history);
                let item = ServerItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                    id: status_id,
                }));
                store.save(id, None, None, &[item])?;
                Ok::<_, io::Error>(status_id)
            })
            .await?
        }
    }

    /// Record the outcome of a `/status` request. The report is model output
    /// about the thread, not a message the model should ever read back.
    pub(crate) async fn status_finished(
        &self,
        id: ThreadId,
        status_id: StatusId,
        result: Result<StatusReport, String>,
    ) -> io::Result<()> {
        let record = match result {
            Ok(report) => StatusRecord::Received {
                id: status_id,
                report,
            },
            Err(error) => StatusRecord::Failed {
                id: status_id,
                error,
            },
        };
        let item = ServerItem::Custom(ServerExtension::Status(record));
        let live = self
            .live
            .lock()
            .unwrap()
            .get(&id)
            .map(|thread| thread.state.clone());
        if let Some(state) = live {
            let writes = state.lock().unwrap().writes.clone();
            let _guard = writes.lock().await;
            let store = self.store.clone();
            let saved = item.clone();
            tokio::task::spawn_blocking(move || store.save(id, None, None, &[saved])).await??;
            state.lock().unwrap().publish_item(item);
        } else {
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || store.save(id, None, None, &[item])).await??;
        }
        Ok(())
    }

    pub fn update_preferences(&self, change: PreferenceChange) -> io::Result<Preferences> {
        match &change {
            PreferenceChange::Model(config)
            | PreferenceChange::Favourite(config)
            | PreferenceChange::Worker(Some(config)) => {
                worker::resolve(&self.server, config)?;
            }
            PreferenceChange::Worker(None) | PreferenceChange::Unfavourite(_) => (),
        }
        self.store.update_preferences(change)
    }

    pub fn stop_worker(&self, id: ThreadId, name: &str) -> io::Result<()> {
        let live = self.live.lock().unwrap();
        let thread = live
            .get(&id)
            .ok_or_else(|| io::Error::other("thread is not attached"))?;
        thread
            .supervisor
            .stop_worker(name)
            .map_err(io::Error::other)
    }

    /// Serialize with parent settings writes. Install only after saving.
    pub fn set_worker(&self, id: ThreadId, config: Option<ModelConfig>) -> io::Result<ThreadInfo> {
        let role = config
            .as_ref()
            .map(|config| worker::resolve(&self.server, config))
            .transpose()?;
        let state = self
            .live
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| t.state.clone())
            .ok_or_else(|| io::Error::other("attach to the thread first"))?;
        let writes = state.lock().unwrap().writes.clone();
        let _guard = writes.blocking_lock();
        let live = self.live.lock().unwrap();
        let thread = live
            .get(&id)
            .filter(|t| Arc::ptr_eq(&state, &t.state))
            .ok_or_else(|| io::Error::other("thread reopened; reconnect first"))?;
        let install = thread
            .supervisor
            .prepare_subagents(role)
            .map_err(io::Error::other)?;
        let mut options = state.lock().unwrap().snapshot.options.clone();
        options.worker = config;
        self.store.save(id, Some(&options), None, &[])?;
        install();
        {
            let mut state = state.lock().unwrap();
            state.snapshot.options = options;
            state.worker_warning = None;
        }
        let info = self.store.thread(id)?;
        broadcast_thread(&live, &info, false);
        Ok(info)
    }

    pub fn fork_thread(&self, id: ThreadId) -> io::Result<ThreadInfo> {
        self.store.fork_thread(id)
    }

    pub fn delete_thread(&self, id: ThreadId) -> io::Result<SessionInfo> {
        let mut live = self.live.lock().unwrap();
        if live.get(&id).is_some_and(Live::in_use) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Thread is running or still open. Finish the work and close it first.",
            ));
        }
        let session = self.store.delete_thread(id)?;
        live.remove(&id);
        broadcast_update(&live, &session);
        Ok(session)
    }

    fn workspace_tools(&self, session: Option<&SessionInfo>) -> io::Result<Option<WorkspaceTools>> {
        let Some(roots) = &self.server.workspaces else {
            return Ok(None);
        };
        if let Some(session) = session
            && let Some(directory) = self.store.workspace(session.workspace_id)?.directory
        {
            return self.server.bound_tools(&directory).map(Some);
        }
        Ok(Some(roots.legacy.clone()))
    }

    pub fn open(
        &self,
        id: Option<ThreadId>,
        session_id: Option<u64>,
        options: Option<SessionOptions>,
    ) -> io::Result<Attachment> {
        let mut live = self.live.lock().unwrap();
        let resolve = |options: &SessionOptions| {
            self.server
                .resolve_model(&options.provider, &options.model)
                .map_err(io::Error::other)
        };
        let (session, thread, mut snapshot, model, bound, worker_role, worker_warning) =
            match (id, options) {
                (Some(id), None) if session_id.is_none() => {
                    if let Some(thread) = live.get(&id)
                        && !thread.pump.is_finished()
                    {
                        return Ok(thread.attach());
                    }
                    let thread = self.store.thread(id)?;
                    let mut snapshot = self.store.load(id)?;
                    reconcile_thread(&self.store, &mut snapshot)?;
                    let model = resolve(&snapshot.options)?;
                    let session = self.store.session(thread.session_id)?;
                    let bound = self.workspace_tools(Some(&session))?;
                    // Unavailable workers must not block access to existing history.
                    let (worker_role, warning) = match snapshot
                        .options
                        .worker
                        .as_ref()
                        .map(|c| worker::resolve(&self.server, c))
                        .transpose()
                    {
                        Ok(role) => (role, None),
                        Err(e) => (
                            None,
                            Some(format!(
                                "Worker unavailable: {e}. Choose /worker to change or disable it."
                            )),
                        ),
                    };
                    (
                        session,
                        thread,
                        snapshot,
                        model,
                        bound,
                        worker_role,
                        warning,
                    )
                }
                (None, Some(options)) => {
                    let worker_role = options
                        .worker
                        .as_ref()
                        .map(|c| worker::resolve(&self.server, c))
                        .transpose()?;
                    let model = crate::server::require_agent(resolve(&options)?)
                        .map_err(io::Error::other)?;
                    let session = session_id.map(|id| self.store.session(id)).transpose()?;
                    let bound = self.workspace_tools(session.as_ref())?;
                    let web = session_id
                        .is_none()
                        .then(|| self.server.registry.web_backend())
                        .transpose()?;
                    let thread = self
                        .store
                        .create_thread_with_web(session_id, options, web)?;
                    let session = match session {
                        Some(session) => session,
                        None => self.store.session(thread.session_id)?,
                    };
                    let snapshot = SessionSnapshot {
                        id: thread.id,
                        options: thread.options.clone(),
                        history: ServerHistory::default(),
                        turn: TurnStatus::default(),
                        pending: vec![],
                    };
                    (session, thread, snapshot, model, bound, worker_role, None)
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected a thread ID or new thread options",
                    ));
                }
            };
        snapshot.options.context_window = model.spec().context_window;
        let id = snapshot.id;
        let titles = Titles::new(self, thread.fork_point, &snapshot);
        let (messages, approvals) = mpsc::unbounded_channel();
        let auto_approve = Arc::new(AtomicBool::new(session.auto_approve));
        let options = snapshot.options.clone();
        let history = snapshot.messages();
        let checkpoint = snapshot.checkpoint();
        let state = Arc::new(Mutex::new(State {
            worker_warning,
            active: false,
            auto_approve: auto_approve.clone(),
            titles,
            snapshot,
            preview: Preview::default(),
            events: broadcast::channel(1024).0,
            pending: HashMap::new(),
            writes: Arc::new(tokio::sync::Mutex::new(())),
        }));
        let identity = Arc::new(Mutex::new(ModelIdentity {
            provider: options.provider.clone(),
            model: options.model.clone(),
        }));
        let workspace_root = self
            .store
            .workspace(session.workspace_id)?
            .directory
            .or_else(|| {
                bound
                    .as_ref()
                    .and_then(|tools| tools.external.as_ref())
                    .map(|external| external.root().to_owned())
            })
            .or_else(|| {
                self.server
                    .workspaces
                    .as_ref()
                    .and_then(|roots| roots.configured_root().map(Path::to_path_buf))
            });
        let review_thread = {
            let identity = identity.clone();
            let workspace_root = workspace_root.clone();
            Arc::new(move || {
                let identity = identity.lock().unwrap();
                ReviewThread {
                    provider: identity.provider.clone(),
                    model: identity.model.clone(),
                    workspace: workspace_root.clone(),
                }
            }) as Arc<dyn Fn() -> ReviewThread + Send + Sync>
        };
        let reviewer: Arc<dyn Reviewer> = Arc::new(ModelReviewer::new(
            self.server.resolve.clone(),
            self.server.config().review_model.clone(),
            REVIEW_TIMEOUT,
        ));
        let review = Some(ReviewSetup {
            reviewer,
            thread: review_thread,
        });
        let managed = bound.is_some();
        let external = bound.as_ref().and_then(|tools| tools.external.clone());
        let inner = bound.map_or_else(|| (self.server.executor)(id), |tools| tools.local);
        let events = state.lock().unwrap().events.clone();
        let web = match self.store.web_backend(session.id)?.as_deref() {
            None => None,
            Some("generic") => Some(celeste_tools::web::tools(None)),
            Some("deepseek") => Some(celeste_tools::web::tools(Some(self.server.registry.clone()))),
            Some(_) => return Err(io::Error::other("unknown web backend")),
        }
        .transpose()
        .map_err(io::Error::other)?;
        let tools = Arc::new(
            Reviewed::new(
                inner,
                managed,
                external,
                auto_approve.clone(),
                messages,
                review,
                events,
            )
            .with_web(web),
        );
        // The system prompt is the client's, else the operator's `prompt.md`,
        // else celeste's own, with `persona.md` appended whichever applies. User
        // and workspace AGENTS.md follow the persona, and the environment block
        // always comes last: it is fact about the session, not part of anyone's
        // persona.
        let base = match &options.system {
            Some(system) => system.clone(),
            None => crate::prompt::chat(self.server.config_dir())?,
        };
        let appended = crate::prompt::persona(self.server.config_dir())?;
        let persona = crate::prompt::with_persona(&base, &appended);
        let agents =
            instructions::system_block(self.server.config_dir(), workspace_root.as_deref());
        let spec = model.spec();
        let context = Arc::new(context::Context::new(format!(
            "{}/{}",
            spec.provider, spec.name
        )));
        let config = self.server.config();
        let mut builder = Agent::builder(model)
            .worker_tools()
            .subagents(worker_role)
            .max_subagents(config.max_workers)
            .limits(TurnLimits {
                max_rounds: config.max_turns,
                max_duration: config.max_duration.map(Duration::from_secs),
            })
            .compaction(config.compaction.clone())
            .models(Arc::new(Models {
                provider: Mutex::new(options.provider.clone()),
                identity,
                resolve: self.server.resolve.clone(),
            }))
            .tools(tools)
            .system(context.system(&persona, &agents))
            .subagent_context(Arc::new(ChildContext(agents)))
            .context(context);
        if let Some(level) = options.reasoning {
            builder = builder.reasoning(level);
        }
        let handle = builder
            .try_build()
            .map_err(io::Error::other)?
            .with_id(id)
            .with_history(history)
            .with_checkpoint(checkpoint)
            .spawn();
        let (commands, input) = mpsc::unbounded_channel();
        let supervisor = handle.supervisor().clone();
        let pump = tokio::spawn(run(
            handle,
            input,
            approvals,
            state.clone(),
            self.store.clone(),
            Arc::downgrade(&self.live),
        ));
        let thread = Live {
            supervisor,
            session_id: session.id,
            state,
            commands,
            pump,
        };
        let attachment = thread.attach();
        live.insert(id, thread);
        Ok(attachment)
    }
}

fn broadcast_title(
    store: &Store,
    live: &HashMap<ThreadId, Live>,
    thread: &ThreadInfo,
    locked: bool,
) -> io::Result<()> {
    let session = store.session(thread.session_id)?;
    if session.main_thread_id == Some(thread.id) {
        broadcast_update(live, &session);
    }
    broadcast_thread(live, thread, locked);
    Ok(())
}

fn broadcast_thread(live: &HashMap<ThreadId, Live>, update: &ThreadInfo, locked: bool) {
    for thread in live
        .values()
        .filter(|thread| thread.session_id == update.session_id)
    {
        let mut state = thread.state.lock().unwrap();
        if locked && state.snapshot.id == update.id {
            state.titles = None;
        }
        state.send(ServerEvent::ThreadUpdated(update.clone()));
    }
}

fn broadcast_update(live: &HashMap<ThreadId, Live>, session: &SessionInfo) {
    for thread in live
        .values()
        .filter(|thread| thread.session_id == session.id)
    {
        let mut state = thread.state.lock().unwrap();
        let previous = state
            .auto_approve
            .swap(session.auto_approve, Ordering::SeqCst);
        state.send(ServerEvent::SessionUpdated(session.clone()));
        if previous != session.auto_approve {
            for id in state.pending.keys().copied().collect::<Vec<_>>() {
                state.decide(id, false);
            }
        }
    }
}

impl Live {
    fn in_use(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.active || state.events.receiver_count() > 0
    }

    fn attach(&self) -> Attachment {
        let state = self.state.lock().unwrap();
        Attachment {
            active: state.active,
            snapshot: state.snapshot.clone(),
            commands: self.commands.clone(),
            // Capture the prefix and subscribe under the same lock as publish.
            preview: state
                .preview
                .replay(state.snapshot.id)
                .into_iter()
                .chain(state.worker_warning.clone().map(ServerEvent::WorkerWarning))
                .collect(),
            events: state.events.subscribe(),
            pending: state.pending.values().map(|r| r.approval.clone()).collect(),
        }
    }
}

impl State {
    fn send(&self, event: ServerEvent) {
        let _ = self.events.send(Arc::new(event));
    }

    fn request(&mut self, request: ApprovalRequest) {
        let id = request.approval.id;
        if !request.cancel.is_cancelled()
            && !request.reply.is_closed()
            && !self.pending.contains_key(&id)
        {
            self.send(ServerEvent::Approval(request.approval.clone()));
            self.pending.insert(id, request);
        }
    }

    fn decide(&mut self, id: u64, allow: bool) {
        if let Some(request) = self.pending.remove(&id) {
            self.send(ServerEvent::Settled(id));
            let _ = request.reply.send(allow);
        }
    }

    fn publish(&mut self, event: Event) {
        self.preview.update(&event.kind);
        self.pending.retain(|&id, request| {
            if request.cancel.is_cancelled() || request.reply.is_closed() {
                let _ = self.events.send(Arc::new(ServerEvent::Settled(id)));
                false
            } else {
                true
            }
        });
        if let Some(item) = event.kind.history_item() {
            self.snapshot.history.push_agent(item);
        }
        match &event.kind {
            EventKind::Idle {
                reason: IdleReason::Shutdown,
            } => {
                self.active = false;
                self.snapshot.pending.clear();
            }
            EventKind::Idle { .. } => self.active = false,
            EventKind::TurnStarted { turn } => {
                self.active = true;
                self.snapshot.turn.active = Some(*turn);
            }
            EventKind::TurnFinished { outcome, .. } => {
                self.snapshot.turn.active = None;
                self.snapshot.turn.last_outcome = Some(*outcome);
            }
            EventKind::CompactionStarted { .. } => self.active = true,
            EventKind::QueueUpdated { pending } => {
                self.snapshot.pending = pending.clone();
            }
            EventKind::Configured {
                model,
                provider,
                context_window,
                reasoning,
            } => {
                self.snapshot.options.context_window = *context_window;
                self.snapshot.options.model.clone_from(model);
                self.snapshot.options.provider.clone_from(provider);
                self.snapshot.options.reasoning = *reasoning;
            }
            _ => {}
        }
        self.send(ServerEvent::Agent(event));
    }

    /// Append a server-owned history item and show it to everyone attached.
    fn publish_item(&mut self, item: ServerItem) {
        self.snapshot.history.push(item.clone());
        self.send(ServerEvent::Item(item));
    }
}

struct Titles {
    fork_point: usize,
    generator: Option<title::Generator>,
}

fn publish_title(store: &Store, live: &Weak<Threads>, id: ThreadId, text: &str, generated: bool) {
    let Some(live) = live.upgrade() else { return };
    let live = live.lock().unwrap();
    if let Ok(Some(thread)) = store.auto_title(id, text, generated) {
        let _ = broadcast_title(store, &live, &thread, generated);
    }
}

impl Titles {
    fn new(sessions: &Sessions, fork_point: usize, snapshot: &SessionSnapshot) -> Option<Self> {
        let messages = snapshot.messages();
        let history = messages.get(fork_point..)?;
        if !sessions.store.can_title(snapshot.id).ok()? {
            return None;
        }
        let model = sessions.server.config().title_model.clone();
        let generate = model != crate::config::TitleModel::Disabled
            && !history
                .iter()
                .any(|message| message.role == Role::User && !message.subagent_report);
        Some(Self {
            fork_point,
            generator: generate.then(|| title::Generator {
                model,
                resolve: sessions.server.resolve.clone(),
            }),
        })
    }

    // Run on the blocking pool after committing a user message. Publish the
    // provisional title first, even when the title model responds immediately.
    fn update(state: Arc<Mutex<State>>, store: Arc<Store>, live: Weak<Threads>) {
        let (id, provisional, task) = {
            let mut state = state.lock().unwrap();
            let State {
                titles, snapshot, ..
            } = &mut *state;
            let Some(titles) = titles else { return };
            let messages = snapshot.messages();
            let history = &messages[titles.fork_point..];
            let task = titles.generator.take().and_then(|generator| {
                let prompt = title::prompt(history.last()?)?;
                Some((generator, snapshot.options.clone(), prompt))
            });
            (snapshot.id, title::generate(history), task)
        };
        if let Some(text) = provisional {
            publish_title(&store, &live, id, &text, false);
        }
        if let Some((generator, options, prompt)) = task {
            tokio::spawn(async move {
                if let Some(text) = generator.complete(options, prompt).await {
                    spawn_blocking(move || publish_title(&store, &live, id, &text, true));
                }
            });
        }
    }
}

/// Close out whatever the process left open: an interrupted turn, unanswered
/// tool calls, and lifecycle records without a terminal item.
fn reconcile_thread(store: &Store, snapshot: &mut SessionSnapshot) -> io::Result<()> {
    let mut turn_changed = false;
    if snapshot.turn.active.is_some() {
        snapshot.turn.active = None;
        snapshot.turn.last_outcome = Some(TurnOutcome::Interrupted);
        turn_changed = true;
    }
    let mut items: Vec<ServerItem> = Vec::new();
    for message in repair(&snapshot.messages()) {
        items.push(HistoryItem::Message(message));
    }
    let mut compactions: Vec<CompactionId> = Vec::new();
    let mut statuses: Vec<StatusId> = Vec::new();
    for item in &snapshot.history.items {
        match item {
            HistoryItem::Compaction(CompactionRecord::Started { id, .. }) => compactions.push(*id),
            HistoryItem::Compaction(CompactionRecord::Ended { id, .. }) => {
                compactions.retain(|open| open != id)
            }
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested { id })) => {
                statuses.push(*id)
            }
            HistoryItem::Custom(ServerExtension::Status(
                StatusRecord::Received { id, .. } | StatusRecord::Failed { id, .. },
            )) => statuses.retain(|open| open != id),
            _ => {}
        }
    }
    for id in compactions {
        items.push(HistoryItem::Compaction(CompactionRecord::Ended {
            id,
            outcome: CompactionOutcome::Failed {
                error: "interrupted before completion".into(),
            },
        }));
    }
    for id in statuses {
        items.push(ServerItem::Custom(ServerExtension::Status(
            StatusRecord::Failed {
                id,
                error: "interrupted before completion".into(),
            },
        )));
    }
    if !items.is_empty() {
        snapshot.history.extend(items.clone());
    }
    if turn_changed || !items.is_empty() {
        store.save(
            snapshot.id,
            None,
            turn_changed.then_some(&snapshot.turn),
            &items,
        )?;
    }
    Ok(())
}

fn server_item(item: HistoryItem<()>) -> ServerItem {
    match item {
        HistoryItem::Message(message) => HistoryItem::Message(message),
        HistoryItem::Compaction(compaction) => HistoryItem::Compaction(compaction),
        HistoryItem::Configured(configured) => HistoryItem::Configured(configured),
        HistoryItem::Custom(()) => unreachable!("agent history never has custom items"),
    }
}

async fn persist(
    store: &Arc<Store>,
    event: &Event,
    options: &mut SessionOptions,
    turn: &mut TurnStatus,
) -> io::Result<()> {
    let mut options_changed = false;
    let mut turn_changed = false;
    match &event.kind {
        EventKind::TurnStarted { turn: id } => {
            turn.active = Some(*id);
            turn_changed = true;
        }
        EventKind::TurnFinished { outcome, .. } => {
            turn.active = None;
            turn.last_outcome = Some(*outcome);
            turn_changed = true;
        }
        EventKind::Configured {
            model,
            provider,
            context_window,
            reasoning,
        } => {
            options.context_window = *context_window;
            options.model.clone_from(model);
            options.provider.clone_from(provider);
            options.reasoning = *reasoning;
            options_changed = true;
        }
        _ => {}
    }
    let items: Vec<ServerItem> = event
        .kind
        .history_item()
        .into_iter()
        .map(server_item)
        .collect();
    let options = options_changed.then(|| options.clone());
    let turn = turn_changed.then_some(*turn);
    if options.is_none() && turn.is_none() && items.is_empty() {
        return Ok(());
    }
    let store = store.clone();
    let id = event.thread;
    spawn_blocking(move || store.save(id, options.as_ref(), turn.as_ref(), &items)).await??;
    Ok(())
}

async fn run(
    mut handle: ThreadHandle,
    mut commands: mpsc::UnboundedReceiver<ClientCommand>,
    mut approvals: mpsc::UnboundedReceiver<ApprovalRequest>,
    state: Arc<Mutex<State>>,
    store: Arc<Store>,
    live: Weak<Threads>,
) {
    let id = handle.id();
    let (mut options, mut turn) = {
        let state = state.lock().unwrap();
        (state.snapshot.options.clone(), state.snapshot.turn)
    };
    let terminal = loop {
        tokio::select! {
            biased;
            event = handle.next() => {
                let Some(event) = event else { break None };
                if matches!(event.kind, EventKind::Idle { reason: IdleReason::Shutdown }) {
                    break Some(event);
                }
                let writes = state.lock().unwrap().writes.clone();
                let guard = writes.lock().await;
                if matches!(event.kind, EventKind::Configured { .. }) {
                    options.worker.clone_from(&state.lock().unwrap().snapshot.options.worker);
                }
                if let Err(error) = persist(&store, &event, &mut options, &mut turn).await {
                    drop(guard);
                    break Some(Event::new(id, EventKind::Failed {
                        error: format!("session save failed: {error}"),
                    }));
                }
                let user = matches!(&event.kind, EventKind::Committed { content } if content.role == Role::User && !content.subagent_report);
                let update_title = {
                    let mut state = state.lock().unwrap();
                    state.publish(event);
                    user && state.titles.is_some()
                };
                drop(guard);
                if update_title {
                    let store = store.clone();
                    let live = live.clone();
                    let state = state.clone();
                    let _ = spawn_blocking(move || Titles::update(state, store, live)).await;
                }
            }
            Some(request) = approvals.recv() => state.lock().unwrap().request(request),
            command = commands.recv() => match command {
                Some(ClientCommand::Decide { id, allow }) => state.lock().unwrap().decide(id, allow),
                Some(ClientCommand::Agent(command)) => {
                    let accepted = {
                        let mut state = state.lock().unwrap();
                        let rejected = match &command {
                            celeste_agent::Command::Say { message } => {
                                celeste_protocol::validate_input(message)
                                    .err()
                                    .map(|reason| EventKind::SteerRejected { reason })
                            }
                            celeste_agent::Command::Interject { message } => {
                                if let Err(reason) = celeste_protocol::validate_input(message) {
                                    Some(EventKind::SteerRejected { reason })
                                } else if state.snapshot.turn.active.is_none() {
                                    Some(EventKind::SteerRejected {
                                        reason: "no turn is running to steer".into(),
                                    })
                                } else {
                                    None
                                }
                            }
                            celeste_agent::Command::Retry => {
                                if state.active {
                                    Some(EventKind::RetryRejected {
                                        reason: "thread is busy".into(),
                                    })
                                } else if !state.snapshot.pending.is_empty() {
                                    Some(EventKind::RetryRejected {
                                        reason: "clear pending messages before retrying".into(),
                                    })
                                } else if !state.snapshot.turn.retryable() {
                                    Some(EventKind::RetryRejected {
                                        reason: "nothing to retry".into(),
                                    })
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(kind) = rejected {
                            state.publish(Event::new(id, kind));
                            false
                        } else {
                            if matches!(
                                &command,
                                celeste_agent::Command::Say { .. }
                                    | celeste_agent::Command::Interject { .. }
                                    | celeste_agent::Command::Compact { .. }
                                    | celeste_agent::Command::Retry
                            ) {
                                state.active = true;
                            }
                            true
                        }
                    };
                    if accepted {
                        handle.command(command);
                    }
                }
                None => break None,
            },
            _ = sleep(DETACHED_TIMEOUT) => {
                let Some(live) = live.upgrade() else { return };
                let mut threads = live.lock().unwrap();
                if commands.is_empty() && threads.get(&id).is_some_and(|thread| !thread.in_use()) {
                    threads.remove(&id);
                    return;
                }
            }
        }
    };
    if let Some(live) = live.upgrade() {
        live.lock().unwrap().remove(&id);
    }
    if let Some(event) = terminal {
        state.lock().unwrap().publish(event);
    }
}

#[cfg(test)]
mod workers;

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_agent::{CancelScope, Command, SettingsChange};
    use celeste_core::{Message, Script, ScriptedModel, ToolCall};
    use serde_json::json;
    use tokio::time::timeout;

    #[test]
    fn preview_replays_only_uncommitted_output() {
        let mut preview = Preview::default();
        let id = ThreadId::from(1);
        for text in ["hello", " world"] {
            preview.update(&EventKind::Delta {
                delta: Delta::text(text),
            });
        }
        let replay = preview.replay(id);
        assert_eq!(replay.len(), 1);
        let ServerEvent::Agent(event) = &replay[0] else {
            panic!("expected agent event");
        };
        assert_eq!(event.thread, id);
        assert_eq!(
            event.kind,
            EventKind::Delta {
                delta: Delta::text("hello world")
            }
        );
        preview.update(&EventKind::Committed {
            content: Message::assistant("final"),
        });
        assert!(preview.replay(id).is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn changes_reach_siblings_without_authorizing_stale_approvals() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let path = outside.path().canonicalize().unwrap().join("out");
        let write = ToolCall::new("a", "write", json!({"path":path, "content":"blocked"}));
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![write]),
            Script::says("done"),
            Script::says("other"),
        ]));
        let provider = model.clone();
        crate::Config {
            title_model: crate::config::TitleModel::Disabled,
            ..Default::default()
        }
        .save(&config.path().join(crate::Config::FILE_NAME))
        .unwrap();
        let server = Server::load_or_init_in(config.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap()
            .with_resolver(move |_, _| Ok(provider.clone()));
        let sessions = Sessions::new(server).unwrap();
        let root = sessions.create_workspace(project.path()).unwrap();
        let session = sessions.store.create_session(root.id, "new").unwrap();
        let open = || {
            sessions
                .open(None, Some(session.id), Some(SessionOptions::new("p", "m")))
                .unwrap()
        };
        let mut main = open();
        let mut sibling = open();
        let say = |text: &str| {
            ClientCommand::Agent(Command::Say {
                message: Message::user(text),
            })
        };
        timeout(Duration::from_secs(5), async {
            main.commands.send(say("first task")).unwrap();
            let id = loop {
                if let ServerEvent::Approval(request) = &*main.events.recv().await.unwrap() {
                    break request.id;
                }
            };
            let updated = sessions.store.session(session.id).unwrap();
            assert_eq!(updated.title, "first task");
            assert_eq!(
                *sibling.events.recv().await.unwrap(),
                ServerEvent::SessionUpdated(updated)
            );
            assert!(matches!(
                &*sibling.events.recv().await.unwrap(),
                ServerEvent::ThreadUpdated(thread) if thread.id == main.snapshot.id && thread.title == "first task"
            ));
            let enabled = sessions.set_auto_approve(session.id, true).unwrap();
            for thread in [&mut main, &mut sibling] {
                assert_eq!(
                    *thread.events.recv().await.unwrap(),
                    ServerEvent::SessionUpdated(enabled.clone())
                );
            }
            assert_eq!(*main.events.recv().await.unwrap(), ServerEvent::Settled(id));
            main.commands
                .send(ClientCommand::Decide { id, allow: true })
                .unwrap();
            for (thread, is_main) in [(&mut main, true), (&mut sibling, false)] {
                if !is_main {
                    thread.commands.send(say("side task")).unwrap();
                }
                while !matches!(
                    &*thread.events.recv().await.unwrap(),
                    ServerEvent::Agent(Event {
                        kind: EventKind::Idle { .. },
                        ..
                    })
                ) {}
            }
            assert_eq!(sessions.store.session(session.id).unwrap(), enabled);
            assert!(!path.exists());
            let requests = model.requests();
            assert!(requests[0].tools.iter().any(|tool| {
                tool.name == "bash" && tool.schema["properties"].get("unsandboxed").is_some()
            }));
            for request in &requests[1..] {
                assert_eq!(request.tools, requests[0].tools);
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failed_resolution_does_not_create_an_empty_thread() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::load_or_init_in(dir.path())
            .unwrap()
            .with_resolver(|provider, _| {
                Err(celeste_core::ModelError::provider(provider, "unavailable"))
            });
        let sessions = Sessions::new(server).unwrap();
        assert!(
            sessions
                .open(None, None, Some(SessionOptions::new("p", "m")))
                .is_err()
        );
        assert!(sessions.list().unwrap().is_empty());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn reattach_approval_then_cancel_and_switch_model_without_relaxing_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        crate::Config {
            coding_workspace: Some(root.path().to_owned()),
            title_model: crate::config::TitleModel::Disabled,
            ..Default::default()
        }
        .save(&dir.path().join(crate::Config::FILE_NAME))
        .unwrap();
        let outside = tempfile::tempdir().unwrap();
        let output = outside.path().canonicalize().unwrap().join("out");
        let args = json!({"path":output, "content":"accepted"});
        let write = ToolCall::new("repeated", "write", args.to_string().into());
        let forbidden = ToolCall::new("escape", "bash", json!({"command":"true", "sandbox":false}));
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![write.clone()]),
            Script::calls(vec![forbidden, write]),
            Script::says("done"),
        ]));
        let server = Server::load_or_init_in(dir.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap()
            .with_resolver(move |provider, name| {
                assert!(matches!(
                    (provider, name),
                    ("test", "first") | ("new", "direct:variant")
                ));
                Ok(model.clone())
            });
        let sessions = Sessions::new(server).unwrap();
        let mut first = sessions
            .open(None, None, Some(SessionOptions::new("test", "first")))
            .unwrap();
        let id = first.snapshot.id;
        let say = || {
            ClientCommand::Agent(Command::Say {
                message: Message::user("go"),
            })
        };
        timeout(Duration::from_secs(5), async {
            first.commands.send(say()).unwrap();
            let approval = loop {
                if let ServerEvent::Approval(request) = &*first.events.recv().await.unwrap() {
                    break request.clone();
                }
            };
            assert_eq!(approval.call.arguments, args);
            let saved = sessions.store.load(id).unwrap();
            assert_eq!(saved.messages().len(), 2);
            assert!(saved.messages()[1].is_tool_use());
            drop(first);
            let mut other = sessions.open(Some(id), None, None).unwrap();
            assert_eq!(other.pending, std::slice::from_ref(&approval));
            other
                .commands
                .send(ClientCommand::Agent(Command::Cancel {
                    scope: CancelScope::Turn,
                }))
                .unwrap();
            assert_eq!(
                *other.events.recv().await.unwrap(),
                ServerEvent::Settled(approval.id)
            );
            while !matches!(
                &*other.events.recv().await.unwrap(),
                ServerEvent::Agent(Event {
                    kind: EventKind::Idle { .. },
                    ..
                })
            ) {}
            assert!(
                sessions
                    .open(Some(id), None, None)
                    .unwrap()
                    .pending
                    .is_empty()
            );
            assert!(!output.exists());
            other
                .commands
                .send(ClientCommand::Agent(Command::Configure {
                    settings: SettingsChange::model("new:direct:variant"),
                }))
                .unwrap();
            other.commands.send(say()).unwrap();
            let mut denied = false;
            let mut accepted = false;
            loop {
                match &*other.events.recv().await.unwrap() {
                    ServerEvent::Approval(request) => {
                        assert!(denied);
                        assert_eq!(request.call.name, "write");
                        assert_ne!(request.id, approval.id);
                        for (id, allow) in [
                            (approval.id, false),
                            (request.id, true),
                            (request.id, false),
                        ] {
                            other
                                .commands
                                .send(ClientCommand::Decide { id, allow })
                                .unwrap();
                        }
                        accepted = true;
                    }
                    ServerEvent::Agent(Event {
                        kind: EventKind::ToolFinished(result),
                        ..
                    }) if result.tool == "bash" => denied = result.is_denied(),
                    ServerEvent::Agent(Event {
                        kind: EventKind::Idle { .. },
                        ..
                    }) => break,
                    _ => {}
                }
            }
            assert!(accepted);
            assert_eq!(std::fs::read_to_string(output).unwrap(), "accepted");
            let saved = sessions.store.load(id).unwrap();
            let messages = saved.messages();
            assert_eq!(messages.len(), 7);
            assert!(messages[2].tool_results().next().unwrap().is_cancelled());
            assert_eq!(saved, sessions.open(Some(id), None, None).unwrap().snapshot);
            other
                .commands
                .send(ClientCommand::Agent(Command::Shutdown))
                .unwrap();
            assert!(matches!(
                &*other.events.recv().await.unwrap(),
                ServerEvent::Agent(Event {
                    kind: EventKind::Idle {
                        reason: IdleReason::Shutdown
                    },
                    ..
                })
            ));
            assert!(sessions.live.lock().unwrap().is_empty());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn compaction_lifecycle_items_record_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let mut options = SessionOptions::new("scripted", "first");
        let mut turn = TurnStatus::default();
        let id = store.create_thread(None, options.clone()).unwrap().id;
        store
            .save(
                id,
                Some(&options),
                None,
                &[
                    HistoryItem::Message(Message::user("question")),
                    HistoryItem::Message(Message::assistant("answer")),
                ],
            )
            .unwrap();
        let compaction = CompactionId(0);
        let started = Event::new(
            id,
            EventKind::CompactionStarted {
                id: compaction,
                automatic: false,
                instructions: Some("Keep dates".into()),
            },
        );
        persist(&store, &started, &mut options, &mut turn)
            .await
            .unwrap();
        let ended = Event::new(
            id,
            EventKind::CompactionEnded {
                id: compaction,
                outcome: CompactionOutcome::Completed {
                    summary: "kept".into(),
                    covered_messages: 2,
                    estimated_tokens: 20,
                },
            },
        );
        persist(&store, &ended, &mut options, &mut turn)
            .await
            .unwrap();
        let snapshot = store.load(id).unwrap();
        assert_eq!(
            snapshot.history.items,
            [
                HistoryItem::Message(Message::user("question")),
                HistoryItem::Message(Message::assistant("answer")),
                HistoryItem::Compaction(CompactionRecord::Started {
                    id: compaction,
                    automatic: false,
                    instructions: Some("Keep dates".into()),
                }),
                HistoryItem::Compaction(CompactionRecord::Ended {
                    id: compaction,
                    outcome: CompactionOutcome::Completed {
                        summary: "kept".into(),
                        covered_messages: 2,
                        estimated_tokens: 20,
                    },
                }),
            ]
        );
        assert_eq!(
            snapshot.checkpoint(),
            Some(celeste_protocol::Checkpoint {
                summary: "kept".into(),
                covered_messages: 2,
            })
        );
    }

    #[test]
    fn reconcile_repairs_open_tools_and_lifecycle_records() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let options = SessionOptions::new("scripted", "first");
        let id = store.create_thread(None, options.clone()).unwrap().id;
        let compaction = CompactionId(0);
        let status = StatusId(0);
        let items = vec![
            HistoryItem::Message(Message::user("go")),
            HistoryItem::Message(Message::tool_use(vec![ToolCall::new(
                "c",
                "read",
                json!({"path": "a"}),
            )])),
            HistoryItem::Compaction(CompactionRecord::Started {
                id: compaction,
                automatic: true,
                instructions: None,
            }),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status,
            })),
        ];
        let turn = TurnStatus {
            active: Some(celeste_protocol::TurnId(1)),
            last_outcome: None,
        };
        store.save(id, Some(&options), Some(&turn), &items).unwrap();
        let mut snapshot = store.load(id).unwrap();
        reconcile_thread(&store, &mut snapshot).unwrap();
        assert_eq!(
            snapshot.turn,
            TurnStatus {
                active: None,
                last_outcome: Some(TurnOutcome::Interrupted),
            }
        );
        let messages = snapshot.messages();
        celeste_core::check(&messages).unwrap();
        assert_eq!(messages.len(), 3);
        assert!(messages[2].tool_results().next().unwrap().is_cancelled());
        assert_eq!(snapshot.history.items.len(), 7);
        assert!(matches!(
            snapshot.history.items[5],
            HistoryItem::Compaction(CompactionRecord::Ended {
                outcome: CompactionOutcome::Failed { .. },
                ..
            })
        ));
        assert!(matches!(
            snapshot.history.items[6],
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Failed { .. }))
        ));
        assert_eq!(store.load(id).unwrap(), snapshot);
        let mut again = snapshot.clone();
        reconcile_thread(&store, &mut again).unwrap();
        assert_eq!(again, snapshot);
    }
}

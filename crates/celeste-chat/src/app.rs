use std::{
    collections::{HashMap, VecDeque},
    time::Instant,
};

use celeste_client::{
    Approval, CancelScope, Client, Command, CompactionOutcome, CompactionRecord, EventKind,
    ModelConfig, PendingKind, PendingMessage, PreferenceChange, ProviderId, ProviderInfo, QueueId,
    ReviewEvent, ServerEvent, Session, SessionInfo, SessionOptions, SettingsChange, StatusReport,
    ThreadId, ThreadInfo, TurnOutcome, WorkspaceInfo,
};
use celeste_core::{Delta, Message, Reasoning};
mod attachments;
use attachments::Load;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures_util::future::BoxFuture;
use ratatui::layout::Rect;

use crate::{
    Result,
    commands::{self, Command as SlashCommand, CommandSet},
    input::Input,
    menu::{Action, Choice, Menu, Page, Prompt},
    provider::Registration,
    transcript::Transcript,
};

pub enum Deletion {
    Session(SessionInfo),
    Thread { id: ThreadId, title: String },
}

/// A transient message above the composer.
pub enum Notice {
    Error(String),
    Note(String),
}

type DraftKey = (u64, Option<ThreadId>);

const SETTINGS_PENDING: &str = "Settings will change after this round";

pub struct App {
    pub(super) client: Client,
    pub registration: Option<Registration>,
    pub live: Option<Session>,
    pub workspace: WorkspaceInfo,
    pub sessions: Vec<SessionInfo>,
    pub selected: usize,
    pub deleting: Option<Deletion>,
    pub deletion_shown: bool,
    pub deletion_buttons: Vec<(Rect, bool)>,
    pub session_rows: Vec<(u16, usize)>,
    pub session: Option<SessionInfo>,
    next_auto_approve: bool,
    pub status: Option<BoxFuture<'static, celeste_client::Result<StatusReport>>>,
    pub thread: Option<ThreadId>,
    threads: Vec<ThreadInfo>,
    pub options: SessionOptions,
    pub transcript: Transcript,
    pub input: Input,
    pub(super) loading: Option<Load>,
    drafts: HashMap<DraftKey, Input>,
    pub menus: Vec<Menu>,
    pub prompt: Option<(Prompt, Input)>,
    pub notice: Option<Notice>,
    pub pending: Vec<PendingMessage>,
    pub pending_buttons: Vec<(Rect, QueueId)>,
    pub retryable: bool,
    cancel_armed: bool,
    pub approvals: VecDeque<Approval>,
    pub reviewed: Option<u64>,
    pub review_buttons: Vec<(Rect, u64, bool)>,
    pub review_area: Rect,
    pub toggle_rows: Vec<(Rect, usize)>,
    pub review_top: usize,
    pub review_max: usize,
    pub started: Option<Instant>,
    pub compacting: bool,
    pub running_subagents: usize,
    pub instances: Vec<celeste_client::SubagentInstance>,
    defaults: SessionOptions,
    pub subagent_command: String,
    pub instance_scroll: usize,
    pub waiting_for_subagents: bool,
    pending_settings: usize,
    pub hits: Vec<(Rect, Page)>,
    pub rows: Vec<(u16, usize)>,
    pub menu_area: Rect,
    pub page_height: usize,
    pub quit: bool,
    /// Standalone pickers return the chosen model instead of applying it.
    pub(crate) pick_only: bool,
    pub(crate) picked: Option<ModelConfig>,
}

impl App {
    pub fn new(client: Client, options: SessionOptions, workspace: WorkspaceInfo) -> Self {
        Self {
            client,
            registration: None,
            defaults: options.clone(),
            options,
            workspace,
            live: None,
            sessions: vec![],
            selected: 0,
            deleting: None,
            deletion_shown: false,
            deletion_buttons: vec![],
            session_rows: vec![],
            session: None,
            next_auto_approve: false,
            status: None,
            thread: None,
            threads: vec![],
            transcript: Transcript::default(),
            input: Input::default(),
            loading: None,
            drafts: HashMap::new(),
            menus: vec![],
            prompt: None,
            notice: None,
            pending: vec![],
            pending_buttons: vec![],
            retryable: false,
            cancel_armed: false,
            approvals: VecDeque::new(),
            reviewed: None,
            review_buttons: vec![],
            review_area: Rect::default(),
            toggle_rows: vec![],
            review_top: 0,
            review_max: 0,
            started: None,
            compacting: false,
            running_subagents: 0,
            instances: vec![],
            subagent_command: String::new(),
            instance_scroll: 0,
            waiting_for_subagents: false,
            pending_settings: 0,
            hits: vec![],
            rows: vec![],
            menu_area: Rect::default(),
            page_height: 1,
            quit: false,
            pick_only: false,
            picked: None,
        }
    }

    pub fn error(&mut self, error: String) {
        self.notice = Some(Notice::Error(error));
    }

    fn note(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice::Note(text.into()));
    }

    pub fn busy(&self) -> bool {
        self.started.is_some()
    }

    pub fn on_list(&self) -> bool {
        self.session.is_none()
    }

    fn commands(&self) -> &'static CommandSet {
        if self.on_list() {
            &commands::session_list::COMMANDS
        } else {
            &commands::chat::COMMANDS
        }
    }

    pub fn auto_approve(&self) -> bool {
        self.session
            .as_ref()
            .map_or(self.next_auto_approve, |s| s.auto_approve)
    }

    async fn set_auto_approve(&mut self, enabled: bool) -> Result<()> {
        if let Some(session) = &self.session {
            self.session = Some(self.client.set_auto_approve(session.id, enabled).await?);
        } else {
            self.next_auto_approve = enabled;
        }
        self.note(if enabled {
            "Auto-approve ON"
        } else {
            "Auto-approve OFF"
        });
        Ok(())
    }

    pub fn status_pending(&self) -> bool {
        self.status.is_some()
    }

    pub fn finish_status(&mut self, result: celeste_client::Result<StatusReport>) {
        self.status = None;
        if let Err(error) = result {
            // The report itself arrives as a history item; only failing to
            // fetch one needs a notice here.
            self.error(format!("Status unavailable: {error}"));
        }
    }

    pub fn current_thread(&self) -> Option<&ThreadInfo> {
        let id = self.thread?;
        self.threads.iter().find(|t| t.id == id)
    }

    async fn session_info(client: &Client, workspace_id: u64, id: u64) -> Result<SessionInfo> {
        client
            .sessions(workspace_id)
            .await?
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| "This session is no longer on the server".into())
    }

    async fn attached(
        &mut self,
        client: Client,
        workspace: WorkspaceInfo,
        session_id: u64,
        live: Option<Session>,
    ) -> Result<()> {
        let session = Self::session_info(&client, workspace.id, session_id).await?;
        let threads = client.threads(session_id).await?;
        if let Some(live) = &live
            && !threads.iter().any(|t| t.id == live.id())
        {
            return Err("This thread is no longer in the session".into());
        }
        self.change_chat(Some(session), live.as_ref().map(Session::id));
        self.client = client;
        self.workspace = workspace;
        self.threads = threads;
        let mut resume_notice: Option<String> = None;
        if let Some(live) = live {
            if live.active_at_attach() {
                self.started = Some(Instant::now());
            }
            let snapshot = live.snapshot();
            self.options = snapshot.options.clone();
            self.transcript.reset(snapshot.history.clone());
            self.pending = snapshot.pending.clone();
            self.retryable = snapshot.pending.is_empty() && snapshot.turn.retryable();
            if self.retryable {
                resume_notice = match snapshot.turn.last_outcome {
                    Some(TurnOutcome::Cancelled) => Some("Turn cancelled · /retry".into()),
                    Some(TurnOutcome::Failed) => Some("Turn failed · /retry".into()),
                    Some(TurnOutcome::Interrupted) => Some("Turn interrupted · /retry".into()),
                    _ => None,
                };
            }
            if let Some(checkpoint) = snapshot.checkpoint() {
                self.transcript.compacted(checkpoint.covered_messages, None);
            }
            self.live = Some(live);
        }
        self.pending_settings = 0;
        self.notice = None;
        if let Some(note) = resume_notice {
            self.note(note);
        }
        Ok(())
    }

    async fn switch_thread(&mut self, id: Option<ThreadId>) -> Result<()> {
        let session_id = self.session.as_ref().ok_or("Enter a session first")?.id;
        let live = match id {
            Some(id) => self.client.attach(id).await?,
            None => self
                .client
                .create_thread(session_id, self.options.clone())
                .await
                .map_err(|error| {
                    format!(
                        "Could not start this thread. Check /model or celeste provider list. {error}"
                    )
                })?,
        };
        self.attached(
            self.client.clone(),
            self.workspace.clone(),
            session_id,
            Some(live),
        )
        .await
    }

    pub async fn reconnect(&mut self, client: Client) -> Result<()> {
        let workspace = client
            .workspaces()
            .await?
            .into_iter()
            .find(|w| w.id == self.workspace.id)
            .ok_or("This workspace is no longer on the server")?;
        if let Some(session) = &self.session {
            let live = if let Some(id) = self.thread {
                Some(client.attach(id).await?)
            } else {
                None
            };
            self.attached(client, workspace, session.id, live).await?;
        } else {
            self.client = client;
            self.browse(workspace).await?;
        }
        self.note("Reconnected");
        Ok(())
    }

    pub fn disconnected(&mut self, error: String) {
        self.live = None;
        self.started = None;
        self.instances.clear();
        self.running_subagents = 0;
        self.waiting_for_subagents = false;
        self.compacting = false;
        self.pending_settings = 0;
        self.pending.clear();
        self.pending_buttons.clear();
        self.retryable = false;
        self.cancel_armed = false;
        self.approvals.clear();
        self.reset_review();
        self.error(format!("Disconnected. Try /reconnect.  {error}"));
    }

    fn reset_review(&mut self) {
        self.reviewed = None;
        self.review_buttons.clear();
        self.review_area = Rect::default();
        self.review_top = 0;
        self.review_max = 0;
    }

    fn start_compaction(&mut self) {
        self.started.get_or_insert_with(Instant::now);
        self.compacting = true;
        self.notice = None;
    }

    pub fn receive(&mut self, event: ServerEvent) {
        let kind = match event {
            ServerEvent::Agent(event) => event.kind,
            ServerEvent::WorkerWarning(message) => {
                self.error(message);
                return;
            }
            ServerEvent::Item(item) => {
                self.transcript.apply_item(item);
                return;
            }
            ServerEvent::SessionUpdated(session) => {
                if self.session.as_ref().is_some_and(|s| s.id == session.id) {
                    self.session = Some(session);
                    self.refresh_thread_menu();
                }
                return;
            }
            ServerEvent::ThreadUpdated(thread) => {
                self.update_thread(thread);
                return;
            }
            ServerEvent::Approval(request) => {
                self.deleting = None;
                if self.approvals.is_empty() {
                    self.reset_review();
                    self.transcript.top = None;
                    self.notice = None;
                }
                if !self.approvals.iter().any(|a| a.id == request.id) {
                    self.approvals.push_back(request);
                }
                return;
            }
            ServerEvent::Settled(id) => {
                if self.approvals.front().is_some_and(|a| a.id == id) {
                    self.reset_review();
                }
                self.approvals.retain(|a| a.id != id);
                return;
            }
            ServerEvent::Review(event) => {
                match event {
                    ReviewEvent::Started { call_id, .. } => {
                        self.transcript.review_started(&call_id)
                    }
                    ReviewEvent::Finished { call_id, .. } | ReviewEvent::Failed { call_id, .. } => {
                        self.transcript.review_finished(&call_id)
                    }
                }
                return;
            }
        };
        match kind {
            EventKind::CompactionStarted {
                id,
                automatic,
                instructions,
            } => {
                self.transcript.apply_compaction(CompactionRecord::Started {
                    id,
                    automatic,
                    instructions,
                });
                self.start_compaction();
            }
            EventKind::CompactionEnded { id, outcome } => {
                if let CompactionOutcome::Completed {
                    covered_messages,
                    estimated_tokens,
                    ..
                } = &outcome
                {
                    self.transcript
                        .compacted(*covered_messages, Some(*estimated_tokens));
                    self.compacting = false;
                }
                self.transcript
                    .apply_compaction(CompactionRecord::Ended { id, outcome });
            }
            EventKind::TurnStarted { .. } => {
                self.started = Some(Instant::now());
                self.compacting = false;
                self.retryable = false;
                self.cancel_armed = false;
                self.transcript.clear_stream();
            }
            EventKind::SubagentActivity {
                running,
                waiting,
                mut instances,
            } => {
                instances.sort_by_key(|i| !i.running);
                // A status change can reorder rows; don't redirect Ctrl-X to
                // a different worker while the user is looking at the list.
                if self.menus.last().is_some_and(|m| m.workers)
                    && let Some(selected) = self.instances.get(self.instance_scroll)
                {
                    self.instance_scroll = instances
                        .iter()
                        .position(|i| i.id == selected.id)
                        .unwrap_or_default();
                }
                self.instances = instances;
                self.running_subagents = running;
                self.waiting_for_subagents = waiting;
            }
            EventKind::TurnFinished { outcome, .. } => {
                self.running_subagents = 0;
                self.waiting_for_subagents = false;
                self.retryable = outcome != TurnOutcome::Completed;
                let label = match outcome {
                    TurnOutcome::Completed => None,
                    TurnOutcome::Cancelled => Some("Turn cancelled"),
                    TurnOutcome::Failed => Some("Turn failed"),
                    TurnOutcome::Interrupted => Some("Turn interrupted"),
                };
                if let Some(label) = label {
                    self.note(format!("{label} · /retry"));
                }
            }
            EventKind::QueueUpdated { pending } => {
                let empty = pending.is_empty();
                self.pending = pending;
                if empty
                    && matches!(
                        &self.notice,
                        Some(Notice::Note(message)) if message.starts_with("Message queued")
                    )
                {
                    self.notice = None;
                }
            }
            EventKind::QueueDropRejected { reason, .. } => {
                self.note(format!("Could not clear message: {reason}"));
            }
            EventKind::SteerRejected { reason } => self.error(reason),
            EventKind::RetryRejected { reason } => {
                if reason == "nothing to retry" {
                    self.retryable = false;
                }
                self.error(reason);
            }
            EventKind::ReasoningRequested => self.transcript.begin_reasoning(),
            EventKind::Delta { delta } => {
                self.started.get_or_insert_with(Instant::now);
                match delta {
                    Delta::Text { text } => self.transcript.streaming.push_str(&text),
                    Delta::Reasoning { text } => self.transcript.push_reasoning(&text),
                    Delta::ToolCallStarted { .. } | Delta::ToolCallArguments { .. } => (),
                }
            }
            EventKind::Committed { content } => self.transcript.commit(content),
            EventKind::ToolFinished(result) => self.transcript.finish_tool(result),
            EventKind::Configured {
                model,
                provider,
                context_window,
                reasoning,
            } => {
                let previous_model = (self.options.provider.clone(), self.options.model.clone());
                let previous_reasoning = self.options.reasoning;
                self.options.model = model.clone();
                self.options.context_window = context_window;
                self.options.provider = provider.clone();
                self.options.reasoning = reasoning;
                let mut changes = Vec::new();
                if previous_model != (provider.clone(), model.clone()) {
                    changes.push(format!("Model: {provider}:{model}"));
                }
                if previous_reasoning != reasoning {
                    changes.push(match reasoning {
                        Some(level) => format!("Reasoning: {level}"),
                        None => "Reasoning: provider default".into(),
                    });
                }
                let waiting = matches!(
                    &self.notice,
                    Some(Notice::Note(message)) if message == SETTINGS_PENDING
                );
                if self.pending_settings > 0 {
                    self.pending_settings -= 1;
                }
                if waiting && self.pending_settings == 0 {
                    self.notice = None;
                } else if !waiting && !changes.is_empty() {
                    self.note(changes.join(" · "));
                }
            }
            EventKind::ConfigureFailed { reason } => {
                if self.pending_settings > 0 {
                    self.pending_settings -= 1;
                }
                self.error(format!("Settings unchanged: {reason}"))
            }
            EventKind::Failed { error } => {
                if std::mem::take(&mut self.compacting) {
                    self.error(format!("Context unchanged: {error}"));
                } else {
                    self.error(error);
                }
            }
            EventKind::Idle { .. } => {
                if std::mem::take(&mut self.compacting) {
                    self.note("Compaction cancelled");
                } else if matches!(
                    &self.notice,
                    Some(Notice::Note(message)) if message.starts_with("Cancelling")
                ) {
                    self.notice = None;
                }
                self.started = None;
                self.transcript.clear_stream();
            }
            EventKind::ChildStopped {
                error: Some(error), ..
            } => self.error(error),
            _ => (),
        }
    }

    pub(crate) async fn start(&mut self, new_session: Option<String>) -> Result<()> {
        let Some(prompt) = new_session else {
            return self.show_sessions().await;
        };
        self.start_session(None).await?;
        self.input.paste(prompt);
        Ok(())
    }

    pub(crate) async fn start_session(&mut self, title: Option<&str>) -> Result<()> {
        self.new_session(title).await?;
        if let Err(error) = self.switch_thread(None).await {
            self.error(error.to_string());
        }
        Ok(())
    }

    async fn new_session(&mut self, title: Option<&str>) -> Result<()> {
        if self.workspace.directory.is_none() {
            return Err("Choose a directory in /workspaces first".into());
        }
        let mut session = self
            .client
            .create_session(self.workspace.id, title.unwrap_or("New session"))
            .await?;
        if let Some(title) = title {
            // Lock the title before the main thread inherits it.
            session = self.client.set_title(session.id, title).await?;
        }
        if std::mem::take(&mut self.next_auto_approve) {
            session = self.client.set_auto_approve(session.id, true).await?;
        }
        self.options = self.defaults.clone();
        self.change_chat(Some(session), None);
        Ok(())
    }

    async fn send(&mut self, message: Message) -> Result<()> {
        let steer = self.busy() && !self.compacting;
        self.deliver(message, steer).await
    }

    async fn deliver(&mut self, message: Message, steer: bool) -> Result<()> {
        let was_enabled = self.auto_approve();
        if self.live.is_none() {
            if self.thread.is_some() {
                return Err("Use /reconnect to resume this thread first".into());
            }
            if self.on_list() {
                self.new_session(None).await?;
            }
            let pending = self.draft_key();
            self.switch_thread(None).await?;
            if let Some(input) = pending.and_then(|key| self.drafts.remove(&key)) {
                self.input = input;
            }
        } else if self.transcript.is_empty() && !was_enabled {
            let session = self.session.as_ref().unwrap();
            self.session =
                Some(Self::session_info(&self.client, self.workspace.id, session.id).await?);
        }
        if !was_enabled && self.auto_approve() {
            return Err("Auto-approve was turned on elsewhere. Use /auto-approve to turn it off or resend to continue.".into());
        }
        let live = self.live.as_mut().unwrap();
        if steer {
            live.interject(message).await?;
        } else {
            live.say(message).await?;
        }
        self.retryable = false;
        self.cancel_armed = false;
        self.transcript.top = None;
        if !steer && self.busy() {
            self.note("Message queued for the next turn");
        }
        Ok(())
    }

    pub(crate) async fn queue(&mut self, message: Message) -> Result<()> {
        if !message.is_user_input() {
            return Err("Use /queue <text> while a turn is running".into());
        }
        if !self.busy() {
            return Err("No turn is running to queue for".into());
        }
        self.deliver(message, false).await
    }

    async fn interrupt_turn(&mut self) -> Result<()> {
        if self.cancel_armed {
            self.quit = true;
            return Ok(());
        }
        if let Some(live) = &mut self.live {
            live.send(Command::Cancel {
                scope: CancelScope::Turn,
            })
            .await?;
        }
        self.cancel_armed = true;
        self.note(if self.compacting {
            "Cancelling compaction · Ctrl-C again to quit"
        } else {
            "Cancelling turn · Ctrl-C again to quit"
        });
        Ok(())
    }

    pub(crate) async fn steer(&mut self, message: Message) -> Result<()> {
        if !message.is_user_input() {
            return Err("Use /steer <text> while a turn is running".into());
        }
        if !self.busy() || self.compacting {
            return Err("No turn is running to steer".into());
        }
        let live = self
            .live
            .as_mut()
            .ok_or("Use /reconnect before steering this thread")?;
        live.interject(message).await?;
        self.transcript.top = None;
        Ok(())
    }

    pub(crate) async fn retry(&mut self) -> Result<()> {
        if self.busy() {
            return Err("Thread is busy. Wait for it to finish before retrying.".into());
        }
        if self.live.is_none() {
            return Err("Use /reconnect before retrying this thread".into());
        }
        if !self.pending.is_empty() {
            return Err("Clear pending messages before retrying".into());
        }
        if !self.retryable {
            return Err("Nothing to retry".into());
        }
        let live = self.live.as_mut().unwrap();
        live.retry().await?;
        self.cancel_armed = false;
        self.transcript.top = None;
        Ok(())
    }

    pub(crate) async fn drop_pending(&mut self, id: QueueId) -> Result<()> {
        let live = self
            .live
            .as_mut()
            .ok_or("Use /reconnect before clearing pending messages")?;
        live.drop_queued(id).await?;
        Ok(())
    }

    pub(crate) fn open_queue(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            self.note("No pending messages");
            return Ok(());
        }
        let choices = self
            .pending
            .iter()
            .map(|item| {
                let kind = match item.kind {
                    PendingKind::Say => "queued",
                    PendingKind::Interject => "steer",
                };
                Choice::new(
                    format!("#{}", item.id.get()),
                    format!("{kind} · {}", item.text),
                    Action::DropQueue(item.id),
                )
            })
            .collect();
        self.menus.push(Menu::fixed("Pending messages", choices));
        Ok(())
    }

    async fn submit(&mut self) -> Result<()> {
        let commands = self.commands();
        if let Some(command) = self.input.command(commands) {
            self.execute_inline(command.command, &command.args, command.start)
                .await?;
        } else {
            let message = self.input.message(commands);
            if message.is_user_input() {
                self.send(message).await?;
            }
            self.input.clear();
        }
        Ok(())
    }

    async fn execute_inline(
        &mut self,
        command: &'static SlashCommand,
        args: &str,
        start: usize,
    ) -> Result<()> {
        let origin = self.draft_key();
        if self.input.command_has_image(start) {
            match command.name {
                "queue" => {
                    self.queue(self.input.command_message(start, command.name))
                        .await?
                }
                "steer" => {
                    self.steer(self.input.command_message(start, command.name))
                        .await?
                }
                _ => return Err(format!("/{} does not accept images", command.name).into()),
            }
        } else {
            self.execute(command, args).await?;
        }
        if origin == self.draft_key() {
            self.input.remove_command(start);
        } else if let Some(input) = origin.and_then(|key| self.drafts.get_mut(&key)) {
            input.remove_command(start);
        }
        Ok(())
    }

    async fn execute(&mut self, command: &'static SlashCommand, args: &str) -> Result<()> {
        command.invoke(self, args).await
    }

    pub(crate) async fn open_page(&mut self, page: Page) -> Result<()> {
        self.open(page).await
    }

    pub(crate) fn provider_picker(&mut self) {
        let choices = ProviderId::ALL
            .into_iter()
            .map(|id| {
                let hint = if id == ProviderId::Codex {
                    "Browser sign-in"
                } else {
                    "API key"
                };
                Choice::new(id.id(), hint, Action::AddProvider(id))
            })
            .collect();
        self.menus.push(Menu::new("Add provider", choices));
    }

    pub(crate) fn add_provider(&mut self, id: ProviderId, catalog_only: bool) {
        self.notice = None;
        self.registration = Some(Registration::start(id, catalog_only, &self.client));
    }

    pub fn registration_result(&mut self, result: Result<Option<ProviderInfo>>) {
        match result {
            Ok(None) => return, // Browser login finished; saving the credential next.
            Ok(Some(info)) => self.note(format!(
                "{} registered · {} agent models · /model to choose",
                info.id,
                info.models.len()
            )),
            Err(error) => self.error(error.to_string()),
        }
        self.registration = None;
    }

    pub(crate) async fn rename(&mut self, title: String) -> Result<()> {
        let id = self.session.as_ref().ok_or("Enter a session first")?.id;
        if let Some(thread) = self.thread {
            let updated = self
                .client
                .set_thread_title(thread, &title)
                .await
                .map_err(|error| format!("Could not update thread title: {error}"))?;
            self.update_thread(updated);
            self.note("Thread title updated");
        } else {
            let session = Self::session_info(&self.client, self.workspace.id, id)
                .await
                .map_err(|error| format!("Could not update session title: {error}"))?;
            if session.main_thread_id.is_some() {
                return Err("Open a thread with /threads before renaming it".into());
            }
            self.session = Some(
                self.client
                    .set_title(id, &title)
                    .await
                    .map_err(|error| format!("Could not update session title: {error}"))?,
            );
            self.note("Session title updated");
        }
        Ok(())
    }

    pub(crate) async fn dump(&mut self, path: &str) -> Result<()> {
        use std::path::{Component, Path};

        let thread = self.thread.ok_or("Open a thread first")?;
        let root = self
            .workspace
            .directory
            .as_ref()
            .ok_or("Choose a workspace directory first")?;
        let relative = Path::new(path);
        if path.contains(char::is_control)
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        {
            return Err("Use /dump <path> with a workspace-relative file path".into());
        }
        let name = relative.file_name().ok_or("Use /dump <path>")?;
        let root = tokio::fs::canonicalize(root).await?;
        let parent = tokio::fs::canonicalize(root.join(relative.parent().unwrap())).await?;
        if !parent.starts_with(&root) {
            return Err("Dump destination must be inside the workspace".into());
        }

        // The live connection's snapshot only reflects the time it was opened.
        let fresh = self.client.attach(thread).await?;
        let text = ron::ser::to_string_pretty(fresh.snapshot(), ron::ser::PrettyConfig::default())?;
        let destination = parent.join(name);
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::io::Write;
            let mut file = tempfile::NamedTempFile::new_in(parent)?;
            file.write_all(text.as_bytes())?;
            file.persist_noclobber(destination)?;
            Ok(())
        })
        .await?
        .map_err(|e| format!("Could not save {path}: {e}"))?;
        self.note(format!("Saved thread to {path}"));
        Ok(())
    }

    pub(crate) async fn compact(&mut self, instructions: String) -> Result<()> {
        self.thread.ok_or("Open a thread first")?;
        if self.busy() {
            return Err("Thread is busy. Wait for it to finish before compacting.".into());
        }
        let live = self
            .live
            .as_mut()
            .ok_or("Use /reconnect before compacting this thread")?;
        if !self.transcript.can_compact() {
            return Err("No new messages to compact".into());
        }
        live.compact(instructions).await?;
        self.start_compaction();
        Ok(())
    }

    pub(crate) async fn apply_worker(&mut self, worker: Option<ModelConfig>) -> Result<()> {
        if self.on_list() {
            self.client
                .update_preferences(PreferenceChange::Worker(worker.clone()))
                .await?;
            self.defaults.worker = worker.clone();
        } else if let Some(id) = self.thread {
            let info = self.client.set_worker(id, worker.clone()).await?;
            self.update_thread(info);
        } else if let Some(config) = &worker {
            self.client
                .validate_model(&config.provider, &config.model)
                .await?;
        }
        self.options.worker = worker;
        Ok(())
    }

    pub(crate) async fn select_id(
        &mut self,
        worker: bool,
        provider: Option<String>,
        model: String,
    ) -> Result<()> {
        let current = if worker {
            self.options.worker.clone()
        } else {
            Some(self.options.main_model())
        };
        let provider = provider.unwrap_or_else(|| {
            current
                .as_ref()
                .map_or_else(|| self.options.provider.clone(), |c| c.provider.clone())
        });
        let mut config = ModelConfig {
            provider,
            model,
            reasoning: None,
        };
        if let Some(c) = current.as_ref().filter(|c| c.same_model(&config)) {
            config.reasoning = c.reasoning;
        } else if let Some(favourite) = self
            .client
            .preferences()
            .await?
            .favourites
            .iter()
            .find(|m| m.same_model(&config))
        {
            config.reasoning = favourite.reasoning;
        }
        self.apply_model(worker, config).await
    }

    async fn apply_model(&mut self, worker: bool, config: ModelConfig) -> Result<()> {
        if self.pick_only {
            self.picked = Some(config);
            return Ok(());
        }
        if worker {
            return self.apply_worker(Some(config)).await;
        }
        if self.on_list() {
            self.client
                .update_preferences(PreferenceChange::Model(config.clone()))
                .await?;
            self.defaults.set_main_model(config.clone());
            self.options.set_main_model(config);
        } else if let Some(live) = &mut self.live {
            self.client
                .validate_model(&config.provider, &config.model)
                .await?;
            let settings = SettingsChange {
                model: Some(format!("{}:{}", config.provider, config.model)),
                reasoning: config.reasoning,
            };
            live.send(Command::Configure { settings }).await?;
            self.pending_settings = self.pending_settings.saturating_add(1);
            if self.busy() {
                self.note(SETTINGS_PENDING);
            }
        } else if self.thread.is_some() {
            return Err("Use /reconnect before changing thread settings".into());
        } else {
            self.client
                .validate_model(&config.provider, &config.model)
                .await?;
            self.options.set_main_model(config);
        }
        Ok(())
    }

    fn draft_key(&self) -> Option<DraftKey> {
        Some((self.session.as_ref()?.id, self.thread))
    }

    fn change_chat(&mut self, session: Option<SessionInfo>, thread: Option<ThreadId>) {
        if let Some(key) = self.draft_key() {
            self.drafts.insert(key, std::mem::take(&mut self.input));
        }
        self.session = session;
        self.thread = thread;
        self.input = self
            .draft_key()
            .and_then(|key| self.drafts.remove(&key))
            .unwrap_or_default();
        self.live = None;
        self.threads.clear();
        self.deleting = None;
        self.status = None;
        self.started = None;
        self.instances.clear();
        self.running_subagents = 0;
        self.waiting_for_subagents = false;
        self.compacting = false;
        self.pending_settings = 0;
        self.pending.clear();
        self.pending_buttons.clear();
        self.retryable = false;
        self.cancel_armed = false;
        self.approvals.clear();
        self.reset_review();
        self.toggle_rows.clear();
        self.transcript.reset(Default::default());
        self.next_auto_approve = false;
    }

    pub async fn show_sessions(&mut self) -> Result<()> {
        self.browse(self.workspace.clone()).await
    }

    async fn browse(&mut self, active: WorkspaceInfo) -> Result<()> {
        let mut sessions = self.client.sessions(active.id).await?;
        sessions.sort_by_key(|s| std::cmp::Reverse(s.id));
        self.selected = self
            .session
            .as_ref()
            .filter(|s| s.workspace_id == active.id)
            .and_then(|s| sessions.iter().position(|row| row.id == s.id))
            .unwrap_or_default();
        self.sessions = sessions;
        self.workspace = active;
        self.options = self.defaults.clone();
        self.change_chat(None, None);
        Ok(())
    }

    async fn enter_selected(&mut self) -> Result<()> {
        let Some(session) = self.sessions.get(self.selected) else {
            return Ok(());
        };
        let session = Self::session_info(&self.client, self.workspace.id, session.id).await?;
        let live = match session.main_thread_id {
            Some(main) => Some(self.client.attach(main).await?),
            None => None,
        };
        self.attached(
            self.client.clone(),
            self.workspace.clone(),
            session.id,
            live,
        )
        .await
    }

    fn update_thread(&mut self, thread: ThreadInfo) {
        let Some(session) = self.session.as_mut().filter(|s| s.id == thread.session_id) else {
            return;
        };
        if self.thread == Some(thread.id) {
            self.options.worker.clone_from(&thread.options.worker);
        }
        if session.main_thread_id == Some(thread.id) {
            session.title.clone_from(&thread.title);
        }
        if let Some(row) = self.threads.iter_mut().find(|row| row.id == thread.id) {
            *row = thread;
        } else {
            self.threads.push(thread);
            self.threads.sort_by_key(|t| std::cmp::Reverse(t.id));
        }
        self.refresh_thread_menu();
    }

    fn refresh_thread_menu(&mut self) {
        let Some(menu) = self.menus.last_mut().filter(|m| m.is_threads()) else {
            return;
        };
        let Some(session) = &self.session else { return };
        let mut updated = Menu::threads(session, &self.threads, self.thread, &self.options.model);
        let selection = menu.choice();
        updated.query = std::mem::take(&mut menu.query);
        if let Some(Action::Attach(id)) = selection {
            updated.selected = updated
                .filtered()
                .iter()
                .position(|c| matches!(c.action, Action::Attach(other) if other == id))
                .unwrap_or_default();
        }
        *menu = updated;
        self.rows.clear();
    }

    async fn threads(&mut self) -> Result<()> {
        let id = self.session.as_ref().ok_or("Enter a session first")?.id;
        let session = Self::session_info(&self.client, self.workspace.id, id).await?;
        self.threads = self.client.threads(id).await?;
        self.threads.sort_by_key(|t| std::cmp::Reverse(t.id));
        self.menus.push(Menu::threads(
            &session,
            &self.threads,
            self.thread,
            &self.options.model,
        ));
        self.session = Some(session);
        Ok(())
    }

    async fn delete_thread(&mut self, id: ThreadId) -> Result<()> {
        let current = self.thread == Some(id);
        if current {
            if self.busy() {
                return Err("Wait for this thread to finish before deleting it".into());
            }
            self.live = None;
        }
        let session = match self.client.delete_thread(id).await {
            Ok(session) => session,
            Err(error) => {
                if current && let Err(reconnect) = self.switch_thread(Some(id)).await {
                    self.disconnected(reconnect.to_string());
                    return Err(
                        format!("Delete failed: {error} Try /reconnect. {reconnect}").into(),
                    );
                }
                return Err(error.into());
            }
        };
        self.menus.clear();
        self.rows.clear();
        let deleted = (session.id, Some(id));
        let main = session.main_thread_id;
        if current {
            self.change_chat(Some(session), None);
        } else {
            self.session = Some(session);
            self.threads.retain(|thread| thread.id != id);
        }
        self.drafts.remove(&deleted);
        if current && let Some(main) = main {
            self.switch_thread(Some(main)).await.map_err(|error| {
                format!("Thread deleted. Could not open main; try /threads. {error}")
            })?;
        }
        self.note(format!("Deleted thread #{id}"));
        Ok(())
    }

    async fn confirm_delete(&mut self, target: Deletion) -> Result<()> {
        match target {
            Deletion::Session(session) => {
                self.client.delete_session(session.id).await?;
                self.drafts.retain(|(id, _), _| *id != session.id);
                self.sessions.retain(|row| row.id != session.id);
                self.selected = self.selected.min(self.sessions.len().saturating_sub(1));
                self.session_rows.clear();
                Ok(())
            }
            Deletion::Thread { id, .. } => self.delete_thread(id).await,
        }
    }

    async fn open(&mut self, page: Page) -> Result<()> {
        match page {
            Page::Workspaces => {
                let mut choices = vec![Choice::new(
                    "+ New workspace",
                    "",
                    Action::Prompt(Prompt::Workspace),
                )];
                for w in self.client.workspaces().await? {
                    let Some(path) = &w.directory else { continue };
                    choices.push(Choice::new(
                        path.display().to_string(),
                        if w.id == self.workspace.id {
                            "current"
                        } else {
                            ""
                        },
                        Action::Browse(w),
                    ));
                }
                self.menus.push(Menu::new("Workspaces", choices));
            }
            Page::Sessions => self.show_sessions().await?,
            Page::Threads => self.threads().await?,
            Page::Workers => {
                self.subagent_command.clear();
                self.instance_scroll = 0;
                self.menus.push(Menu::workers());
            }
            Page::Fork => {
                let id = self.thread.ok_or("Open a thread first")?;
                let fork = self.client.fork_thread(id).await?;
                if let Err(error) = self.switch_thread(Some(fork.id)).await {
                    self.error(format!(
                        "Fork #{} created. Open it in /threads. {error}",
                        fork.id
                    ));
                } else {
                    self.note(format!("Fork of #{id} · /threads to switch back"));
                }
            }
            Page::Model | Page::Worker => {
                let providers = self.client.providers().await?;
                let prefs = self.client.preferences().await?;
                self.menus.push(crate::models::picker(
                    page == Page::Worker,
                    &self.options,
                    providers,
                    prefs.favourites,
                ));
            }
            Page::AutoApprove => {
                let enabled = !self.auto_approve();
                self.set_auto_approve(enabled).await?;
            }
            Page::Theme => {
                let current = crate::theme::current();
                let choices = crate::theme::Theme::ALL
                    .into_iter()
                    .map(|theme| {
                        let hint = if theme == current { "current" } else { "" };
                        Choice::new(theme.name(), hint, Action::Theme(theme))
                    })
                    .collect();
                let mut menu = Menu::new("Theme", choices);
                menu.selected = crate::theme::Theme::ALL
                    .iter()
                    .position(|theme| *theme == current)
                    .unwrap_or_default();
                self.menus.push(menu);
            }
            Page::Status => {
                let id = self.thread.ok_or("Open a thread first")?;
                if self.status_pending() {
                    self.note("Status already in progress");
                } else {
                    let client = self.client.clone();
                    self.status = Some(Box::pin(async move { client.status(id).await }));
                }
            }
            Page::Reconnect => {
                let client = Client::local().map_err(|error| {
                    format!("Start the server with celeste server up, then /reconnect. {error}")
                })?;
                self.reconnect(client).await?;
            }
            Page::Quit => self.quit = true,
        }
        Ok(())
    }

    async fn choose_command(
        &mut self,
        command: &'static SlashCommand,
        complete: bool,
    ) -> Result<()> {
        let mut menu = self.menus.pop().unwrap();
        if self.on_list() {
            if menu.slash && complete && command.takes_args() {
                menu.query = format!("{} ", command.name);
                menu.selected = 0;
                self.menus.push(menu);
                return Ok(());
            }
            let args = if menu.slash {
                menu.query
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, args)| args)
            } else {
                ""
            };
            if let Err(error) = self.execute(command, args).await {
                self.menus.push(menu);
                return Err(error);
            }
            return Ok(());
        }

        let commands = self.commands();
        let inline = menu
            .slash
            .then(|| self.input.slash_token(commands))
            .flatten();
        let exact = menu.slash
            && self
                .input
                .command(commands)
                .is_some_and(|invocation| invocation.command.name == command.name);
        if complete || (command.requires_args() && !exact) {
            self.input
                .complete_command(commands, command.name, command.takes_args());
        } else if exact {
            self.submit().await?;
        } else if let Some(token) = inline {
            self.execute_inline(command, "", token.start).await?;
        } else {
            self.execute(command, "").await?;
        }
        Ok(())
    }

    async fn choose(&mut self, complete: bool) -> Result<()> {
        let Some(menu) = self.menus.last() else {
            return Ok(());
        };
        let Some(action) = menu.choice() else {
            return Ok(());
        };
        self.rows.clear();
        self.menu_area = Rect::default();
        match action {
            Action::Command(command) => return self.choose_command(command, complete).await,
            Action::Browse(workspace) => self.browse(workspace).await?,
            Action::Attach(id) => self.switch_thread(id).await?,
            Action::Prompt(prompt) => {
                self.prompt = Some((prompt, Input::default()));
                return Ok(());
            }
            Action::AddProvider(id) => self.add_provider(id, false),
            Action::Theme(theme) => {
                crate::theme::select(theme)
                    .map_err(|error| format!("Could not save theme: {error}"))?;
                self.transcript.invalidate_theme();
                self.note(format!("Theme: {}", theme.name()));
            }
            Action::WorkerOff => self.apply_worker(None).await?,
            Action::Model(ref provider, ref model) => {
                let config = menu
                    .picker
                    .as_ref()
                    .and_then(|p| p.entry(&action))
                    .map(|e| e.config.clone())
                    .unwrap_or_else(|| ModelConfig {
                        provider: provider.clone(),
                        model: model.clone(),
                        reasoning: None,
                    });
                self.apply_model(menu.picker.as_ref().is_some_and(|p| p.worker), config)
                    .await?;
            }
            Action::DropQueue(id) => self.drop_pending(id).await?,
        }
        self.menus.clear();
        Ok(())
    }

    async fn enter_prompt(&mut self, prompt: Prompt, value: &str) -> Result<()> {
        let value = value.trim();
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err("Enter a single line of text".into());
        }
        match prompt {
            Prompt::Workspace => {
                let workspace = self.client.create_workspace(value).await?;
                self.browse(workspace).await
            }
            Prompt::Budget => {
                let tokens = value
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("Enter a positive token count")?;
                let menu = self.menus.last().ok_or("Select a model first")?;
                let picker = menu.picker.as_ref().ok_or("Select a model first")?;
                let mut config = picker
                    .entry(&menu.choice().ok_or("Select a model first")?)
                    .ok_or("Select a model first")?
                    .config
                    .clone();
                config.reasoning = Some(Reasoning::Budget(tokens));
                self.apply_model(picker.worker, config).await
            }
            Prompt::Model => {
                let (provider, model) = value
                    .split_once(':')
                    .filter(|(p, m)| !p.trim().is_empty() && !m.trim().is_empty())
                    .ok_or("Use provider:model, for example openai:gpt-4o-mini")?;
                let worker = self
                    .menus
                    .last()
                    .and_then(|m| m.picker.as_ref())
                    .is_some_and(|p| p.worker);
                self.select_id(worker, Some(provider.trim().into()), model.trim().into())
                    .await
            }
        }
    }

    fn slash(&mut self) {
        if self.menus.last().is_some_and(|m| m.slash) {
            self.menus.pop();
        }
        let commands = self.commands();
        if let Some(prefix) = self.input.slash(commands)
            && let Some(menu) = Menu::commands(commands, &prefix, true)
        {
            self.menus.push(menu);
        }
    }

    fn scroll(&mut self, amount: isize) {
        if !self.approvals.is_empty() {
            let next = self
                .review_top
                .saturating_add_signed(amount)
                .min(self.review_max);
            if next != self.review_top {
                self.reviewed = None;
                self.review_buttons.retain(|(_, _, allow)| !allow);
                self.review_top = next;
            }
        } else if let Some(menu) = self.menus.last_mut() {
            if self.prompt.is_none() {
                menu.shift(amount.signum());
            }
        } else if self.on_list() {
            self.selected = self
                .selected
                .saturating_add_signed(amount)
                .min(self.sessions.len().saturating_sub(1));
        } else {
            self.transcript.scroll(amount);
        }
    }

    async fn decide(&mut self, id: u64, allow: bool) -> Result<()> {
        if self
            .approvals
            .front()
            .is_none_or(|request| request.id != id)
            || (allow && self.reviewed != Some(id))
        {
            return Ok(());
        }
        self.live
            .as_mut()
            .ok_or("Thread disconnected")?
            .decide(id, allow)
            .await?;
        self.approvals.pop_front();
        self.reset_review();
        Ok(())
    }

    async fn mouse(&mut self, event: MouseEvent) -> Result<()> {
        if self.approvals.is_empty() && self.menus.last().is_some_and(|m| m.workers) {
            match event.kind {
                MouseEventKind::ScrollUp => {
                    self.instance_scroll = self.instance_scroll.saturating_sub(1)
                }
                MouseEventKind::ScrollDown => {
                    self.instance_scroll =
                        (self.instance_scroll + 1).min(self.instances.len().saturating_sub(1))
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some((_, i)) = self.rows.iter().find(|(row, _)| *row == event.row) {
                        self.instance_scroll = *i;
                    }
                }
                _ => (),
            }
            return Ok(());
        }
        let point = (event.column, event.row).into();
        if self.deleting.is_some() {
            if self.deletion_shown
                && event.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(&(_, delete)) = self
                    .deletion_buttons
                    .iter()
                    .find(|(area, _)| area.contains(point))
            {
                if delete {
                    let target = self.deleting.take().unwrap();
                    self.confirm_delete(target).await?;
                } else {
                    self.deleting = None;
                }
            }
            return Ok(());
        }
        if self.approvals.is_empty() {
            if let Some((_, input)) = &mut self.prompt {
                input.mouse(event);
                return Ok(());
            }
            if event.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(menu) = self.menus.last_mut()
            {
                if self.menu_area.contains(point) {
                    if let Some((_, index)) = self.rows.iter().find(|(row, _)| *row == event.row) {
                        menu.selected = *index;
                        self.choose(false).await?;
                    }
                    return Ok(());
                }
                if !menu.slash {
                    self.menus.clear();
                    return Ok(());
                }
            }
        }
        if self.approvals.is_empty()
            && self.menus.is_empty()
            && !self.on_list()
            && let Some(text) = self.transcript.mouse(event)
        {
            if self.input.copy(text) {
                self.note("Copied to clipboard");
            } else {
                self.error("Failed to copy to clipboard".into());
            }
            return Ok(());
        }
        let target = self
            .toggle_rows
            .iter()
            .find(|(area, _)| area.contains(point));
        if event.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some(&(_, id, allow)) = self
                .review_buttons
                .iter()
                .find(|(area, _, _)| area.contains(point))
            {
                return self.decide(id, allow).await;
            }
            if !self.approvals.is_empty() {
                return Ok(());
            }
            if let Some(&(_, id)) = self
                .pending_buttons
                .iter()
                .find(|(area, _)| area.contains(point))
            {
                return self.drop_pending(id).await;
            }
            if let Some(&(_, index)) = target {
                self.transcript.toggle(index);
                self.toggle_rows.clear();
                self.review_buttons.clear();
                self.reviewed = None;
                return Ok(());
            }
        }
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if self.approvals.is_empty()
                    && self.menus.is_empty()
                    && !self.on_list()
                    && self.input.mouse(event)
                {
                    return Ok(());
                }
                let amount = if event.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                if (self.menus.is_empty() || !self.approvals.is_empty())
                    && let Some(&(_, index)) = target
                    && self.transcript.scroll_reasoning(index, amount)
                {
                    return Ok(());
                }
                if !self.approvals.is_empty() && !self.review_area.contains(point) {
                    self.transcript.scroll(amount);
                } else {
                    self.scroll(amount);
                }
            }
            _ if !self.approvals.is_empty() => (),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some((_, page)) = self.hits.iter().find(|(area, _)| area.contains(point)) {
                    self.menus.clear();
                    self.notice = None;
                    self.open(*page).await?;
                } else if !self.menus.is_empty() {
                    self.menus.clear();
                } else if self.on_list()
                    && let Some((_, index)) =
                        self.session_rows.iter().find(|(y, _)| *y == event.row)
                {
                    self.selected = *index;
                    self.enter_selected().await?;
                } else if !self.on_list() && self.input.mouse(event) {
                    self.slash();
                }
            }
            _ if self.menus.is_empty() && !self.on_list() => {
                self.input.mouse(event);
            }
            _ => (),
        }
        Ok(())
    }

    async fn key(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = key.modifiers.is_empty();
        if ctrl && key.code == KeyCode::Char('q') {
            self.quit = true;
            return Ok(());
        }
        if self.deleting.is_some() {
            match key.code {
                KeyCode::Char('y')
                    if self.deletion_shown && plain && key.kind == KeyEventKind::Press =>
                {
                    let target = self.deleting.take().unwrap();
                    self.confirm_delete(target).await?;
                }
                KeyCode::Esc | KeyCode::Char('n') => self.deleting = None,
                _ => (),
            }
            return Ok(());
        }
        if self.approvals.is_empty() && self.menus.last().is_some_and(|m| m.workers) {
            self.notice = None;
            match key.code {
                KeyCode::Esc => {
                    self.menus.pop();
                }
                KeyCode::Enter if self.subagent_command == "/back" => {
                    self.menus.pop();
                }
                KeyCode::Char('x') if ctrl && key.kind == KeyEventKind::Press => {
                    if let (Some(thread), Some(child)) =
                        (self.thread, self.instances.get(self.instance_scroll))
                    {
                        self.client.stop_worker(thread, &child.id).await?;
                    }
                }
                KeyCode::Up | KeyCode::PageUp => {
                    self.instance_scroll = self.instance_scroll.saturating_sub(1)
                }
                KeyCode::Down | KeyCode::PageDown => {
                    self.instance_scroll =
                        (self.instance_scroll + 1).min(self.instances.len().saturating_sub(1))
                }
                KeyCode::Char(c) if !ctrl && self.subagent_command.len() < 16 => {
                    self.subagent_command.push(c)
                }
                KeyCode::Backspace => {
                    self.subagent_command.pop();
                }
                KeyCode::Enter => self.subagent_command.clear(),
                _ => (),
            }
            return Ok(());
        }
        if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            let amount = self.page_height.max(1) as isize;
            self.scroll(if key.code == KeyCode::PageUp {
                -amount
            } else {
                amount
            });
            return Ok(());
        }
        if let Some(request) = self.approvals.front() {
            let id = request.id;
            let allow = match key.code {
                KeyCode::Char('y' | 'n')
                    if key.modifiers == KeyModifiers::CONTROL
                        && key.kind == KeyEventKind::Press =>
                {
                    key.code == KeyCode::Char('y')
                }
                KeyCode::Esc if key.kind == KeyEventKind::Press => false,
                KeyCode::Up => {
                    self.scroll(-1);
                    return Ok(());
                }
                KeyCode::Down => {
                    self.scroll(1);
                    return Ok(());
                }
                _ => return Ok(()),
            };
            return self.decide(id, allow).await;
        }
        if ctrl
            && key.code == KeyCode::Char('c')
            && key.kind == KeyEventKind::Press
            && (self.cancel_armed || self.busy())
        {
            return self.interrupt_turn().await;
        }
        self.notice = None;
        if let Some((prompt, input)) = &mut self.prompt {
            match key.code {
                KeyCode::Esc => self.prompt = None,
                KeyCode::Enter if plain => {
                    let value = input.take();
                    let prompt = prompt.clone();
                    if let Err(error) = self.enter_prompt(prompt, &value).await {
                        self.prompt.as_mut().unwrap().1.paste(value);
                        return Err(error);
                    }
                    self.prompt = None;
                    self.menus.clear();
                }
                _ => {
                    input.key(key);
                }
            }
            return Ok(());
        }
        let on_list = self.on_list();
        let screen_commands = self.commands();
        if !on_list
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER)
            && matches!(key.code, KeyCode::Char('v' | 'V'))
            && self.menus.last().is_none_or(|menu| menu.slash)
        {
            if key.kind == KeyEventKind::Press {
                self.menus.clear();
                self.load_paste(None);
            }
            return Ok(());
        }
        if let Some(menu) = self.menus.last_mut() {
            match key.code {
                KeyCode::Esc => {
                    if menu.slash && !on_list {
                        self.input.dismiss_slash(screen_commands);
                    }
                    self.menus.pop();
                }
                KeyCode::Char('d' | 'p')
                    if menu.is_threads()
                        && key.modifiers == KeyModifiers::CONTROL
                        && key.kind == KeyEventKind::Press =>
                {
                    let Some(Action::Attach(Some(id))) = menu.choice() else {
                        return Err("Select an existing thread first".into());
                    };
                    if key.code == KeyCode::Char('d') {
                        let thread = self
                            .threads
                            .iter()
                            .find(|t| t.id == id)
                            .ok_or("Thread no longer available")?;
                        self.deletion_shown = false;
                        self.deleting = Some(Deletion::Thread {
                            id,
                            title: thread.title.clone(),
                        });
                    } else {
                        self.session = Some(self.client.promote_thread(id).await?);
                        self.refresh_thread_menu();
                        self.note(format!("Thread #{id} is now main"));
                    }
                }
                KeyCode::Left | KeyCode::Right if menu.picker.is_some() && plain => {
                    if let Some(action) = menu.choice()
                        && let Some(entry) = menu.picker.as_mut().unwrap().entry_mut(&action)
                    {
                        entry.step(if key.code == KeyCode::Left { -1 } else { 1 });
                    }
                }
                KeyCode::Char('b' | 'f')
                    if menu.picker.is_some() && ctrl && key.kind == KeyEventKind::Press =>
                {
                    let Some(action) = menu.choice() else {
                        return Ok(());
                    };
                    let picker = menu.picker.as_mut().unwrap();
                    let Some(entry) = picker.entry(&action) else {
                        return Ok(());
                    };
                    if key.code == KeyCode::Char('b') {
                        if !entry.budget {
                            return Err("Model does not support a reasoning budget".into());
                        }
                        self.prompt = Some((Prompt::Budget, Input::default()));
                    } else {
                        let prefs = self.client.update_preferences(entry.change()).await?;
                        picker.update(&prefs.favourites);
                    }
                }
                KeyCode::Delete if menu.is_queue() && plain && key.kind == KeyEventKind::Press => {
                    self.choose(false).await?
                }
                KeyCode::Char('x')
                    if menu.is_queue() && ctrl && key.kind == KeyEventKind::Press =>
                {
                    self.choose(false).await?
                }
                KeyCode::Up | KeyCode::BackTab => menu.shift(-1),
                KeyCode::Down => menu.shift(1),
                KeyCode::Enter | KeyCode::Tab if plain && key.kind == KeyEventKind::Press => {
                    self.choose(key.code == KeyCode::Tab).await?
                }
                KeyCode::Backspace if on_list && menu.slash && menu.query.is_empty() => {
                    self.menus.pop();
                }
                _ if menu.slash && !on_list => {
                    self.input.key(key);
                    self.slash();
                }
                KeyCode::Backspace if menu.searchable => {
                    menu.query.pop();
                    menu.selected = 0;
                }
                KeyCode::Char(c) if menu.searchable && !ctrl => {
                    menu.query.push(c);
                    menu.selected = 0;
                }
                _ => (),
            }
            return Ok(());
        }
        match key.code {
            KeyCode::Char('k') if ctrl => {
                let menu = Menu::commands(screen_commands, "", false).unwrap();
                self.menus.push(menu);
            }
            KeyCode::Char('c') if ctrl => {
                if key.kind != KeyEventKind::Press {
                    return Ok(());
                }
                if !self.input.key(key) {
                    self.quit = true;
                }
            }
            KeyCode::Char('/') if plain && on_list => {
                let menu = Menu::commands(screen_commands, "", true).unwrap();
                self.menus.push(menu);
            }
            KeyCode::Char('x' | 'd') if plain && on_list && key.kind == KeyEventKind::Press => {
                // Ignore buffered confirmation keys until the dialog has been drawn.
                self.deletion_shown = false;
                self.deleting = self
                    .sessions
                    .get(self.selected)
                    .cloned()
                    .map(Deletion::Session);
            }
            KeyCode::Esc if !on_list && self.input.key(key) => (),
            KeyCode::Esc if self.busy() => {
                if let Some(live) = &mut self.live {
                    live.send(Command::Cancel {
                        scope: CancelScope::Turn,
                    })
                    .await?;
                }
            }
            KeyCode::Esc => (),
            KeyCode::Up | KeyCode::Down if plain && on_list => {
                self.scroll(if key.code == KeyCode::Up { -1 } else { 1 });
            }
            KeyCode::Enter | KeyCode::Right if plain && on_list => {
                self.enter_selected().await?;
            }
            KeyCode::Left if plain && !self.on_list() && self.input.is_empty() => {
                self.show_sessions().await?;
            }
            _ if on_list => (),
            KeyCode::Enter if plain && key.kind == KeyEventKind::Press => self.submit().await?,
            _ => {
                if self.input.key(key) {
                    self.slash();
                }
            }
        }
        Ok(())
    }

    pub async fn handle(&mut self, event: Event) -> Result<()> {
        if self.approvals.is_empty()
            && let Some(registration) = &mut self.registration
        {
            if matches!(&event, Event::Key(key) if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                self.quit = true;
            } else {
                self.notice = None;
                if registration.handle(event, &self.client)? {
                    self.registration = None;
                }
            }
            return Ok(());
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key).await?,
            Event::Resize(..) => {
                self.deletion_shown = false;
                self.rows.clear();
                self.menu_area = Rect::default();
                self.toggle_rows.clear();
                self.reset_review();
            }
            Event::Mouse(mouse) if self.deleting.is_some() => {
                self.mouse(mouse).await?;
            }
            _ if self.deleting.is_some() => (),
            Event::Mouse(mouse) => self.mouse(mouse).await?,
            Event::Paste(text) if self.approvals.is_empty() => {
                if let Some((_, input)) = &mut self.prompt {
                    input.paste(text);
                } else if self.on_list() && self.menus.is_empty() {
                    // Pasting into the browser must never create a chat.
                    return Ok(());
                } else if let Some(menu) = self
                    .menus
                    .last_mut()
                    .filter(|m| !m.slash || self.session.is_none())
                {
                    if menu.searchable {
                        menu.query.push_str(text.trim());
                        menu.selected = 0;
                    }
                } else {
                    self.menus.clear();
                    self.load_paste(Some(text));
                }
            }
            _ => (),
        }
        Ok(())
    }
}

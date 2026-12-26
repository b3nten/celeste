use super::*;
use celeste_core::{Part, Role, ToolCall, ToolContext, ToolError, ToolOutput, ToolResult};
use futures_util::StreamExt;
use std::{collections::VecDeque, future::pending};
use supervisor::{News, Question};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until},
};

pub(super) struct Mailbox {
    pub input: mpsc::UnboundedReceiver<Command>,
    pub output: mpsc::UnboundedSender<Event>,
    pub children: mpsc::UnboundedReceiver<News>,
    pub supervisor: Supervisor,
}

enum Input {
    Command(Command),
    Child(News),
}

async fn receive(mail: &mut Option<Mailbox>) -> Input {
    let Some(mail) = mail else {
        return pending().await;
    };
    tokio::select! {
        cmd = mail.input.recv() => Input::Command(cmd.unwrap_or(Command::Shutdown)),
        Some(news) = mail.children.recv() => Input::Child(news),
    }
}

#[derive(Clone, Copy)]
enum Phase {
    Children,
    Completion,
    Tool,
    Compaction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RoundMode {
    Normal,
    Finish,
}

enum Work {
    Turn {
        id: Option<QueueId>,
        kind: PendingKind,
        message: Message,
    },
    Retry,
    Compact(String),
}

struct Steering {
    child: Option<ThreadId>,
    id: Option<QueueId>,
    message: Message,
}

fn report(text: &str) -> Message {
    let mut message = Message::user(text);
    message.subagent_report = true;
    message
}

/// Pending snapshots are small text-only summaries. Attachments contribute
/// their label, never their payload.
fn summary(message: &Message) -> String {
    let mut text = message.text();
    for part in &message.parts {
        if let Part::Attachment(file) = part {
            if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                text.push(' ');
            }
            text.push_str(&format!(
                "[{}: {}]",
                file.media_type,
                file.name.as_deref().unwrap_or("attachment")
            ));
        }
    }
    text
}

pub(super) enum Stop {
    Cancel(CancelScope),
    Error(AgentError),
}

fn turn_outcome<T>(result: &Result<T, Stop>) -> TurnOutcome {
    match result {
        Ok(_) => TurnOutcome::Completed,
        Err(Stop::Cancel(_)) => TurnOutcome::Cancelled,
        Err(Stop::Error(_)) => TurnOutcome::Failed,
    }
}

impl From<Stop> for AgentError {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Cancel(_) => Self::Cancelled,
            Stop::Error(e) => e,
        }
    }
}

pub(super) struct Driver {
    agent: Agent,
    mail: Option<Mailbox>,
    observer: Option<tokio::sync::mpsc::UnboundedSender<EventKind>>,
    queued: VecDeque<Work>,
    token_correction: u32,
    steering: Vec<Steering>,
    questions: Vec<Question>,
    next_queue_id: u64,
    next_compaction: u64,
    changes: Vec<SettingsChange>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.agent.cancel.cancel();
    }
}

impl Driver {
    pub fn direct(mut agent: Agent) -> Self {
        agent.cancel = agent.cancel.child();
        let next_compaction = agent.history_items.next_compaction_id().get();
        Self {
            agent,
            mail: None,
            observer: None,
            queued: VecDeque::new(),
            token_correction: 0,
            steering: vec![],
            questions: vec![],
            next_queue_id: 0,
            next_compaction,
            changes: vec![],
        }
    }

    pub fn actor(agent: Agent, mail: Mailbox) -> Self {
        let next_compaction = agent.history_items.next_compaction_id().get();
        Self {
            agent,
            mail: Some(mail),
            observer: None,
            queued: VecDeque::new(),
            token_correction: 0,
            steering: vec![],
            questions: vec![],
            next_queue_id: 0,
            next_compaction,
            changes: vec![],
        }
    }

    fn emit(&self, kind: EventKind) {
        if let Some(mail) = &self.mail {
            let _ = mail.output.send(Event::new(self.agent.id, kind));
        } else if let Some(observer) = &self.observer {
            let _ = observer.send(kind);
        }
    }

    fn commit(&mut self, content: Message) {
        self.agent.history.push(Arc::new(content.clone()));
        self.agent
            .history_items
            .push(HistoryItem::Message(content.clone()));
        self.emit(EventKind::Committed { content });
    }

    fn next_compaction_id(&mut self) -> CompactionId {
        let id = CompactionId(self.next_compaction);
        self.next_compaction = self.next_compaction.saturating_add(1);
        id
    }

    fn next_queue_id(&mut self) -> QueueId {
        let id = QueueId(self.next_queue_id);
        self.next_queue_id = self.next_queue_id.saturating_add(1);
        id
    }

    fn pending(&self) -> Vec<PendingMessage> {
        let steering = self.steering.iter().filter_map(|item| {
            item.id.map(|id| PendingMessage {
                id,
                kind: PendingKind::Interject,
                text: summary(&item.message),
            })
        });
        let queued = self.queued.iter().filter_map(|work| match work {
            Work::Turn {
                id: Some(id),
                kind,
                message,
            } => Some(PendingMessage {
                id: *id,
                kind: *kind,
                text: summary(message),
            }),
            _ => None,
        });
        steering.chain(queued).collect()
    }

    fn publish_pending(&self) {
        self.emit(EventKind::QueueUpdated {
            pending: self.pending(),
        });
    }

    fn queue_turn(&mut self, message: Message, kind: PendingKind) -> QueueId {
        let id = self.next_queue_id();
        self.queued.push_back(Work::Turn {
            id: Some(id),
            kind,
            message,
        });
        self.publish_pending();
        id
    }

    fn steer(&mut self, message: Message) {
        let id = self.next_queue_id();
        self.steering.push(Steering {
            child: None,
            id: Some(id),
            message,
        });
        self.publish_pending();
    }

    fn take_steering(&mut self) -> Vec<Steering> {
        std::mem::take(&mut self.steering)
    }

    fn drain_steering(&mut self) -> Vec<Message> {
        let steering = self.take_steering();
        if steering.iter().any(|item| item.id.is_some()) {
            self.publish_pending();
        }
        let mut messages: Vec<_> = steering.into_iter().map(|item| item.message).collect();
        // A send already in flight when a question arrives is still a follow-up.
        for q in &mut self.questions {
            if !q.delivered {
                let id = instance::alias(q.child);
                messages.push(report(&format!(
                    "Subagent {id} asks (reply with send_worker to {id})\n{}",
                    q.text
                )));
                q.delivered = true;
            }
        }
        messages
    }

    fn drop_queued(&mut self, id: QueueId) {
        let steering = self.steering.len();
        self.steering.retain(|item| item.id != Some(id));
        let mut removed = self.steering.len() != steering;
        if let Some(index) = self
            .queued
            .iter()
            .position(|work| matches!(work, Work::Turn { id: Some(queued), .. } if *queued == id))
        {
            self.queued.remove(index);
            removed = true;
        }
        if removed {
            self.publish_pending();
        } else {
            self.emit(EventKind::QueueDropRejected {
                id,
                reason: "message already sent".into(),
            });
        }
    }

    fn configure(&mut self, change: SettingsChange) {
        if let Some(ref name) = change.model {
            let resolved = self
                .agent
                .models
                .as_ref()
                .ok_or_else(|| "this agent has a fixed model".to_owned())
                .and_then(|models| models.resolve(name).map_err(|e| e.to_string()));
            match resolved {
                Ok(model) => {
                    self.agent.model = model;
                    self.token_correction = 0;
                }
                Err(reason) => return self.emit(EventKind::ConfigureFailed { reason }),
            }
        }
        if change.model.is_some() || change.reasoning.is_some() {
            self.agent.request.reasoning = change.reasoning;
        }
        if let Some(mail) = &self.mail {
            mail.supervisor.update(&self.agent);
        }
        let (model, provider, context_window) = {
            let spec = self.agent.model.spec();
            (
                spec.name.clone(),
                spec.provider.clone(),
                spec.context_window,
            )
        };
        let reasoning = self.agent.request.reasoning;
        self.agent
            .history_items
            .push(HistoryItem::Configured(ConfiguredEntry {
                provider: provider.clone(),
                model: model.clone(),
                context_window,
                reasoning,
            }));
        self.emit(EventKind::Configured {
            model,
            provider,
            context_window,
            reasoning,
        });
    }

    fn flush_changes(&mut self) {
        for change in std::mem::take(&mut self.changes) {
            self.configure(change);
        }
    }

    fn child(&mut self, news: News, active: bool, waiting: bool) {
        let news = match news {
            News::Question(q) => {
                if active
                    && !q.reply.is_closed()
                    && self
                        .mail
                        .as_ref()
                        .unwrap()
                        .supervisor
                        .active_ids()
                        .contains(&q.child)
                {
                    self.questions.push(q);
                }
                return;
            }
            News::Event(event) => *event,
        };
        if let EventKind::ChildStopped { child, .. } = &news {
            self.questions.retain(|q| q.child != *child);
        }
        let Some(summary) = self.mail.as_ref().unwrap().supervisor.acknowledge(&news) else {
            return; // A cancelled turn cannot wake a later turn.
        };
        let notice = match &news {
            EventKind::ChildSaid { child, text } => {
                let heading = summary
                    .as_ref()
                    .map(instance::Summary::heading)
                    .unwrap_or_else(|| format!("Subagent {child}"));
                Some((*child, report(&format!("{heading}\n{text}"))))
            }
            EventKind::ChildStopped { child, error } if summary.is_some() || error.is_some() => {
                let heading = summary
                    .as_ref()
                    .map(instance::Summary::heading)
                    .unwrap_or_else(|| format!("Subagent {child} failed"));
                Some((
                    *child,
                    report(&format!(
                        "{heading}\n{}",
                        error.as_deref().unwrap_or("Stopped")
                    )),
                ))
            }
            _ => None,
        };
        self.emit(news);
        // Finishing one of several queued tasks changes the displayed task
        // even if the wait continues and the active count stays the same.
        if let Some(summary) = &summary
            && (!waiting || summary.running)
        {
            self.activity(waiting);
        }
        if summary.is_some() && !active {
            // Closing an idle named instance is not a request for another turn.
            return;
        }
        if let Some((child, message)) = notice {
            if active {
                self.steering.push(Steering {
                    child: Some(child),
                    id: None,
                    message,
                });
            } else {
                self.queued.push_back(Work::Turn {
                    id: None,
                    kind: PendingKind::Interject,
                    message,
                });
            }
        }
    }

    pub async fn listen(mut self) {
        let mut turn = TurnId::FIRST;
        while !self.agent.cancel.is_cancelled() {
            if let Some(work) = self.queued.pop_front() {
                if matches!(&work, Work::Turn { id: Some(_), .. }) {
                    self.publish_pending();
                }
                let (outcome, reason) = match work {
                    Work::Turn { message, .. } => {
                        let current = turn;
                        self.emit(EventKind::TurnStarted { turn: current });
                        turn = turn.following();
                        let result = self.turn(message).await;
                        let outcome = turn_outcome(&result);
                        self.emit(EventKind::TurnFinished {
                            turn: current,
                            outcome,
                        });
                        (result.map(drop), IdleReason::TurnComplete)
                    }
                    Work::Retry => {
                        let current = turn;
                        self.emit(EventKind::TurnStarted { turn: current });
                        turn = turn.following();
                        let result = self.retry().await;
                        let outcome = turn_outcome(&result);
                        self.emit(EventKind::TurnFinished {
                            turn: current,
                            outcome,
                        });
                        (result.map(drop), IdleReason::TurnComplete)
                    }
                    Work::Compact(instructions) => {
                        let deadline = self
                            .agent
                            .limits
                            .max_duration
                            .map(|duration| Instant::now() + duration);
                        let result = self.compact(deadline, Some(&instructions)).await;
                        self.flush_changes();
                        (result.map(drop), IdleReason::AwaitingInput)
                    }
                };
                let steering = self.take_steering();
                if !steering.is_empty() {
                    for item in steering {
                        self.queued.push_back(Work::Turn {
                            id: item.id,
                            kind: PendingKind::Interject,
                            message: item.message,
                        });
                    }
                    self.publish_pending();
                }
                match outcome {
                    Err(Stop::Cancel(CancelScope::All)) => break,
                    Err(Stop::Error(e)) => self.emit(EventKind::Failed {
                        error: e.to_string(),
                    }),
                    _ => (),
                }
                self.emit(EventKind::Idle { reason });
                continue;
            }
            tokio::select! {
                _ = self.agent.cancel.cancelled() => break,
                input = receive(&mut self.mail) => match input {
                    Input::Child(news) => self.child(news, false, false),
                    Input::Command(cmd) => match cmd {
                        Command::Say { message } => {
                            self.queue_turn(message, PendingKind::Say);
                        }
                        Command::Interject { message } => {
                            self.queue_turn(message, PendingKind::Interject);
                        }
                        Command::DropQueued { id } => self.drop_queued(id),
                        Command::Retry => self.queued.push_back(Work::Retry),
                        Command::Compact { instructions } => {
                            self.queued.push_back(Work::Compact(instructions));
                        }
                        Command::Configure{settings} => self.configure(settings),
                        Command::Shutdown | Command::Cancel{scope:CancelScope::All} => break,
                        Command::Cancel{..} => (),
                    }
                }
            }
        }
        self.agent.cancel.cancel();
        self.emit(EventKind::Idle {
            reason: IdleReason::Shutdown,
        });
    }

    // Keep the same future pinned while handling non-interrupting commands.
    // In particular, receiving a Say must not restart a provider or tool.
    async fn wait<T>(
        &mut self,
        deadline: Option<Instant>,
        phase: Phase,
        work: impl Future<Output = T>,
    ) -> Result<T, Stop> {
        tokio::pin!(work);
        loop {
            if let Some(result) = self.poll_once(deadline, phase, work.as_mut()).await? {
                return Ok(result);
            }
        }
    }

    // Child waits service the same commands as ordinary tools, but recheck
    // delivery after every mailbox event (including incoming steering).
    async fn poll_once<T>(
        &mut self,
        deadline: Option<Instant>,
        phase: Phase,
        work: impl Future<Output = T>,
    ) -> Result<Option<T>, Stop> {
        let timeout = async {
            match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => pending().await,
            }
        };
        tokio::pin!(timeout);
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Stop::Error(AgentError::Timeout));
        }
        tokio::select! {
            biased;
            _ = self.agent.cancel.cancelled() => return Err(Stop::Cancel(CancelScope::All)),
            _ = &mut timeout => return Err(Stop::Error(AgentError::Timeout)),
            input = receive(&mut self.mail) => match input {
                Input::Child(news) => self.child(news, true, matches!(phase, Phase::Children)),
                Input::Command(cmd) => match cmd {
                    Command::Say { message } => {
                        self.queue_turn(message, PendingKind::Say);
                    }
                    Command::Interject { message } => {
                        self.steer(message);
                        // Guidance interrupts generation, never a tool with
                        // side effects. It lands after the answers either way.
                        if matches!(phase, Phase::Completion) {
                            return Err(Stop::Cancel(CancelScope::Round));
                        }
                    }
                    Command::DropQueued { id } => self.drop_queued(id),
                    Command::Retry => self.queued.push_back(Work::Retry),
                    Command::Compact { instructions } => {
                        self.queued.push_back(Work::Compact(instructions));
                    }
                    Command::Configure{settings} => self.changes.push(settings),
                    Command::Cancel{scope} => return Err(Stop::Cancel(scope)),
                    Command::Shutdown => return Err(Stop::Cancel(CancelScope::All)),
                }
            },
            value = work => return Ok(Some(value)),
        }
        Ok(None)
    }

    pub async fn turn(&mut self, message: Message) -> Result<Run, Stop> {
        self.run_turn(Some(message)).await
    }

    async fn retry(&mut self) -> Result<Run, Stop> {
        self.run_turn(None).await
    }

    fn running_count(&self) -> usize {
        self.mail
            .as_ref()
            .map_or(0, |m| m.supervisor.active_ids().len())
    }

    fn activity(&self, waiting: bool) {
        let Some(mail) = &self.mail else { return };
        let instances = mail.supervisor.live_instances();
        self.emit(EventKind::SubagentActivity {
            running: instances.iter().filter(|i| i.running).count(),
            waiting,
            instances,
        });
    }

    async fn wait_children(
        &mut self,
        deadline: Option<Instant>,
        selected: Option<&[ThreadId]>,
        all: bool,
    ) -> Result<String, Stop> {
        let mut waiting = None;
        let status = loop {
            let supervisor = &self.mail.as_ref().unwrap().supervisor;
            if all {
                // The final round has no tools. Stop blocked workers rather than
                // waiting forever or inventing an answer on the parent's behalf.
                for q in std::mem::take(&mut self.questions) {
                    if supervisor.close_instance(q.child) {
                        let id = instance::alias(q.child);
                        self.steering.push(Steering {
                            child: Some(q.child),
                            id: None,
                            message: report(&format!(
                                "Subagent {id} stopped at the round limit\nUnanswered question: {}",
                                q.text
                            )),
                        });
                        self.emit(EventKind::ChildStopped {
                            child: q.child,
                            error: None,
                        });
                        self.activity(false);
                    }
                }
            } else if let Some(q) = self.questions.first() {
                let id = instance::alias(q.child);
                break format!(
                    "{id} needs clarification. Answer with send_worker or close_worker before waiting."
                );
            }
            let running = supervisor.active_ids();
            if !all && self.steering.iter().any(|s| s.id.is_some()) {
                break "Interrupted by steering; child work continues".into();
            }
            if let Some(ids) = selected {
                if let Some(id) = ids.iter().find(|id| !running.contains(id)) {
                    let alias = instance::alias(*id);
                    let state = self
                        .mail
                        .as_ref()
                        .unwrap()
                        .supervisor
                        .instances()
                        .into_iter()
                        .find(|s| s.id == alias)
                        .map_or("closed", |s| s.status);
                    break format!("{alias} is {state}");
                }
            } else if running.is_empty() || (!all && !self.steering.is_empty()) {
                break String::new();
            }
            if waiting != Some(running.len()) {
                self.activity(true);
                waiting = Some(running.len());
            }
            match self
                .poll_once(deadline, Phase::Children, pending::<()>())
                .await
            {
                Err(Stop::Cancel(CancelScope::Round)) if !all => break "Wait interrupted".into(),
                Err(Stop::Cancel(CancelScope::Round)) | Ok(_) => (),
                Err(stop) => return Err(stop),
            }
        };
        if waiting.is_some() {
            self.activity(false);
        }
        Ok(status)
    }

    async fn delegate(
        &mut self,
        call: &ToolCall,
        deadline: Option<Instant>,
    ) -> Result<ToolResult, Stop> {
        use delegation::Response;
        let supervisor = &self.mail.as_ref().unwrap().supervisor;
        let result = match supervisor.delegate(call) {
            Ok(Response::Wait(ids)) => Ok(self.wait_children(deadline, Some(&ids), false).await?),
            Ok(Response::Spawned(child, name)) => {
                self.emit(EventKind::ChildSpawned { child });
                self.activity(false);
                let id = instance::alias(child);
                let mut output = ToolOutput::text(format!("Spawned {name} with id {id}"));
                output.annotation = Some(id);
                return Ok(ToolResult::ok(&call.id, &call.name, output));
            }
            Ok(Response::Send(child, message)) => {
                let id = instance::alias(child);
                if let Some(index) = self
                    .questions
                    .iter()
                    .position(|q| q.child == child && q.delivered)
                {
                    self.questions
                        .remove(index)
                        .reply
                        .send(message)
                        .map(|_| format!("Answered {id}"))
                        .map_err(|_| ToolError::invalid("worker no longer waiting"))
                } else if supervisor.enqueue(child, Message::user(message), true) {
                    self.activity(false);
                    Ok(format!("Accepted follow-up for {id}"))
                } else {
                    Err(ToolError::invalid(
                        "delegation disabled, subagent closed or concurrency limit reached",
                    ))
                }
            }
            Ok(Response::Closed(child)) => {
                self.questions.retain(|q| q.child != child);
                self.emit(EventKind::ChildStopped { child, error: None });
                self.activity(false);
                self.steering.retain(|item| item.child != Some(child));
                Ok(format!("Closed {}", instance::alias(child)))
            }
            Ok(Response::Text(text)) => {
                self.activity(false);
                Ok(text)
            }
            Err(error) => Err(ToolError::invalid(error)),
        };
        Ok(ToolResult::new(
            &call.id,
            &call.name,
            result.map(ToolOutput::text),
        ))
    }

    pub(super) async fn observed_turn(
        &mut self,
        input: Message,
        events: tokio::sync::mpsc::UnboundedSender<EventKind>,
    ) -> Result<Run, Stop> {
        self.observer = Some(events);
        self.run_turn(Some(input)).await
    }

    async fn run_turn(&mut self, input: Option<Message>) -> Result<Run, Stop> {
        let result = self.turn_inner(input).await;
        if result.is_err()
            && let Some(mail) = &self.mail
            && mail.supervisor.definitions().is_some()
        {
            for id in mail.supervisor.active_ids() {
                if mail.supervisor.close_instance(id) {
                    self.emit(EventKind::ChildStopped {
                        child: id,
                        error: None,
                    });
                }
            }
            self.activity(false);
            // Retain user steering, never enqueue undelivered child reports as a new turn.
            self.steering.retain(|s| s.id.is_some());
            self.questions.clear();
        }
        result
    }

    async fn turn_inner(&mut self, input: Option<Message>) -> Result<Run, Stop> {
        let limits = self.agent.limits;
        let deadline = limits
            .max_duration
            .map(|duration| Instant::now() + duration);
        if let Some(checkpoint) = &self.agent.checkpoint {
            checkpoint
                .validate(&self.agent.history)
                .map_err(Stop::Error)?;
        }
        let turn_start = self.agent.history.len();
        let resume = input.is_none();
        if let Some(message) = input {
            self.commit(message);
        }
        let mut rounds = 0u32;
        loop {
            let mode = if limits.max_rounds.is_some_and(|max| rounds >= max) {
                RoundMode::Finish
            } else {
                RoundMode::Normal
            };
            if mode == RoundMode::Finish && self.running_count() > 0 {
                self.wait_children(deadline, None, true).await?;
                for message in self.drain_steering() {
                    self.commit(message);
                }
            }
            rounds = rounds.saturating_add(1);
            let step = self
                .round(
                    deadline,
                    turn_start,
                    mode,
                    rounds == 1,
                    resume && rounds == 1,
                )
                .await;
            self.flush_changes();
            match step {
                Ok(step)
                    if step.is_finished()
                        && self.steering.is_empty()
                        && self.running_count() > 0 =>
                {
                    let status = self.wait_children(deadline, None, false).await?;
                    if self.questions.first().is_some_and(|q| q.delivered) {
                        self.commit(report(&format!("Subagent awaiting answer\n{status}")));
                    }
                }
                Ok(step) if step.is_finished() && self.steering.is_empty() => {
                    return Ok(Run {
                        messages: self.agent.history.clone(),
                        history: self.agent.history_items.clone(),
                        checkpoint: self.agent.checkpoint.clone(),
                        answer: step.assistant,
                        rounds,
                    });
                }
                Ok(_) | Err(Stop::Cancel(CancelScope::Round)) => (),
                Err(stop) => return Err(stop),
            }
            for message in self.drain_steering() {
                self.commit(message);
            }
        }
    }

    fn request(&self, checkpoint: Option<&Checkpoint>) -> Result<CompletionRequest, Stop> {
        let messages = self
            .agent
            .compactor
            .context(
                &self.agent.history,
                checkpoint,
                self.agent.model.spec().context_window,
            )
            .map_err(Stop::Error)?;
        celeste_core::check(&messages).map_err(|error| Stop::Error(error.into()))?;
        let mut tools = self.agent.tools.specs();
        if let Some(roles) = self
            .mail
            .as_ref()
            .and_then(|m| m.supervisor.advertised_roles())
        {
            tools.extend(delegation::specs(&roles, self.agent.worker_tools));
        }
        let mut system = self.agent.request.system.clone();
        if self.agent.worker_tools && tools.iter().any(|t| t.name == "spawn_worker") {
            let prompt = system.get_or_insert_default();
            prompt.insert_str(0, "Workers start with no conversation history. Give each a self-contained task including relevant user requirements, plan steps and decisions. Answer worker questions with send_worker before waiting or finishing.\n\n");
        }
        Ok(CompletionRequest {
            messages,
            tools,
            system,
            ..self.agent.request.clone()
        })
    }

    async fn compact(
        &mut self,
        deadline: Option<Instant>,
        instructions: Option<&str>,
    ) -> Result<CompletionRequest, Stop> {
        let previous = self.agent.checkpoint.clone();
        let covered = previous
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.covered_messages);
        if self.agent.history.len() <= covered {
            return Err(Stop::Error(AgentError::Compaction(
                "no new history to compact".into(),
            )));
        }
        let id = self.next_compaction_id();
        let automatic = instructions.is_none();
        let preview = instructions
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        self.agent
            .history_items
            .push(HistoryItem::Compaction(CompactionRecord::Started {
                id,
                automatic,
                instructions: preview.clone(),
            }));
        self.emit(EventKind::CompactionStarted {
            id,
            automatic,
            instructions: preview,
        });
        let model = self.agent.model.clone();
        let history = self.agent.history.clone();
        let result = self
            .compact_work(deadline, model, history, previous, covered, instructions)
            .await;
        let outcome = match &result {
            Ok((_, outcome)) => outcome.clone(),
            Err(Stop::Cancel(_)) => CompactionOutcome::Cancelled,
            Err(Stop::Error(error)) => CompactionOutcome::Failed {
                error: error.to_string(),
            },
        };
        self.agent
            .history_items
            .push(HistoryItem::Compaction(CompactionRecord::Ended {
                id,
                outcome: outcome.clone(),
            }));
        self.emit(EventKind::CompactionEnded { id, outcome });
        match result {
            Ok((request, _)) => Ok(request),
            Err(stop) => Err(stop),
        }
    }

    async fn compact_work(
        &mut self,
        deadline: Option<Instant>,
        model: Arc<dyn Model>,
        history: Vec<Arc<Message>>,
        previous: Option<Checkpoint>,
        covered: usize,
        instructions: Option<&str>,
    ) -> Result<(CompletionRequest, CompactionOutcome), Stop> {
        let compactor = self.agent.compactor.clone();
        let work = compactor.compact(model.as_ref(), &history, previous.as_ref(), instructions);
        let checkpoint = self
            .wait(deadline, Phase::Compaction, work)
            .await?
            .map_err(Stop::Error)?;
        checkpoint.validate(&history).map_err(Stop::Error)?;
        if checkpoint.covered_messages <= covered {
            return Err(Stop::Error(AgentError::Compaction(
                "checkpoint did not advance".into(),
            )));
        }
        let request = self.request(Some(&checkpoint))?;
        let estimated_tokens = compaction::estimate(&request);
        if model
            .spec()
            .context_window
            .is_some_and(|limit| limit > 0 && estimated_tokens >= limit)
        {
            return Err(Stop::Error(AgentError::Compaction(
                "checkpoint and remaining context still exceed the model window".into(),
            )));
        }
        let outcome = CompactionOutcome::Completed {
            summary: checkpoint.summary.clone(),
            covered_messages: checkpoint.covered_messages,
            estimated_tokens,
        };
        self.agent.checkpoint = Some(checkpoint);
        self.token_correction = 0;
        Ok((request, outcome))
    }

    pub async fn step(&mut self, deadline: Option<Instant>) -> Result<Step, Stop> {
        celeste_core::check(&self.agent.history).map_err(|error| Stop::Error(error.into()))?;
        let request = CompletionRequest {
            messages: self.agent.history.clone(),
            tools: self.agent.tools.specs(),
            ..self.agent.request.clone()
        };
        self.execute(deadline, request, RoundMode::Normal).await
    }

    async fn round(
        &mut self,
        deadline: Option<Instant>,
        turn_start: usize,
        mode: RoundMode,
        opening: bool,
        resume: bool,
    ) -> Result<Step, Stop> {
        let mut request = self.request(self.agent.checkpoint.as_ref())?;
        let window = self.agent.model.spec().context_window;
        let covered = self
            .agent
            .checkpoint
            .as_ref()
            .map_or(0, |checkpoint| checkpoint.covered_messages);
        let used = compaction::estimate(&request).saturating_add(self.token_correction);
        if self.agent.history.len().saturating_sub(covered) > 1
            && self.agent.compactor.should_compact(&request, window, used)
        {
            request = self.compact(deadline, None).await?;
            if self
                .agent
                .checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.covered_messages > turn_start)
            {
                let original = self.agent.history[turn_start].text();
                let mut resume = String::from(match mode {
                    RoundMode::Normal => {
                        "Continue the unfinished task from the checkpoint and recent results. \
                         Do not repeat completed work."
                    }
                    RoundMode::Finish => "Use the checkpoint and recent results for your answer.",
                });
                let budget = window.map_or(4096, |limit| (limit as usize / 2).min(4096));
                if original.len() <= budget {
                    resume.push_str("\nOriginal user request:\n");
                    resume.push_str(&original);
                }
                request.messages.push(Arc::new(Message::user(resume)));
            }
            for message in self.drain_steering() {
                request.messages.push(Arc::new(message.clone()));
                self.commit(message);
            }
        }
        if resume
            && self
                .agent
                .history
                .last()
                .is_some_and(|message| message.role == Role::Assistant)
        {
            request.messages.push(Arc::new(Message::user(
                "Continue the interrupted turn from the saved history. Do not repeat completed \
                 work.",
            )));
        }
        if let Some(context) = &self.agent.context
            && (opening || context.every_round())
        {
            // The turn's facts travel with this request and no other: the
            // transcript keeps what the user and the model said, so the model
            // is never handed an old clock as though it were the current one.
            let spec = self.agent.model.spec();
            let text = context.refresh(&format!("{}/{}", spec.provider, spec.name));
            if !text.trim().is_empty() {
                request.messages.push(Arc::new(Message::user(text)));
            }
        }
        if mode == RoundMode::Finish {
            request.tools.clear();
            request.messages.push(Arc::new(Message::user(
                "The tool round limit has been reached. Give your final answer now without calling \
                 tools. Use the results so far and clearly identify any unfinished work or blockers.",
            )));
        }
        self.execute(deadline, request, mode).await
    }

    async fn execute(
        &mut self,
        deadline: Option<Instant>,
        request: CompletionRequest,
        mode: RoundMode,
    ) -> Result<Step, Stop> {
        let model = self.agent.model.clone();
        let tools = self.agent.tools.clone();
        let failed = |e: celeste_core::ModelError| Stop::Error(e.into());
        use celeste_core::Reasoning;
        if !matches!(
            request.reasoning,
            None | Some(Reasoning::Off | Reasoning::Budget(0))
        ) {
            self.emit(EventKind::ReasoningRequested);
        }
        let mut stream = self
            .wait(deadline, Phase::Completion, model.stream(&request))
            .await?
            .map_err(failed)?;
        loop {
            match self.wait(deadline, Phase::Completion, stream.next()).await {
                Ok(Some(delta)) => self.emit(EventKind::Delta {
                    delta: delta.map_err(failed)?,
                }),
                Ok(None) => break,
                Err(stop) => {
                    if !stream.partial().is_blank() {
                        self.commit(stream.partial().clone());
                    }
                    return Err(stop);
                }
            }
        }
        // The stream is exhausted. Don't let a just-arrived command discard
        // its authoritative end message between the final delta and commit.
        let mut assistant = stream.finish().await.map_err(failed)?;
        if mode == RoundMode::Finish && (assistant.is_tool_use() || assistant.is_blank()) {
            let text = assistant.text();
            let answer = if text.trim().is_empty() {
                "The round limit was reached before the model provided a final answer.".to_owned()
            } else {
                text
            };
            assistant = Message {
                usage: assistant.usage,
                ..Message::assistant(answer)
            };
        }
        if let Some(usage) = assistant.usage {
            let answer_tokens = compaction::message_tokens(&assistant) as u32;
            let measured = usage.input_tokens.saturating_add(usage.output_tokens);
            let estimated = compaction::estimate(&request).saturating_add(answer_tokens);
            self.token_correction = measured.saturating_sub(estimated);
        }
        self.commit(assistant.clone());
        let history = assistant
            .tool_calls()
            .next()
            .is_some()
            .then(|| Arc::new(self.agent.history.clone()))
            .unwrap_or_default();
        let mut stop = None;
        // Keep the combined base64 payload of a tool round below the 16 MiB frame limit.
        let mut remaining = 8 * 1024 * 1024usize;
        let mut results = vec![];
        for call in assistant.tool_calls() {
            self.emit(EventKind::ToolRequested { call: call.clone() });
            let mut ctx = ToolContext::new(self.agent.cancel.child()).with_history(history.clone());
            ctx.input = Some(self.agent.model.spec().input);
            let cancelled = || ToolResult::new(&call.id, &call.name, Err(ToolError::Cancelled));
            let mut result = if stop.is_some() {
                cancelled()
            } else {
                let result = if self.agent.worker_tools && delegation::worker_tool(&call.name) {
                    if self
                        .mail
                        .as_ref()
                        .is_some_and(|m| m.supervisor.advertised_roles().is_some())
                    {
                        self.delegate(call, deadline).await
                    } else {
                        Ok(ToolResult::new(
                            &call.id,
                            &call.name,
                            Err(ToolError::invalid("workers disabled")),
                        ))
                    }
                } else if !self.agent.worker_tools
                    && delegation::reserved(&call.name)
                    && self
                        .mail
                        .as_ref()
                        .is_some_and(|m| m.supervisor.definitions().is_some())
                {
                    self.delegate(call, deadline).await
                } else {
                    self.wait(deadline, Phase::Tool, tools.execute(call, &ctx))
                        .await
                };
                match result {
                    Ok(result) => result,
                    Err(reason) => {
                        ctx.cancel.cancel();
                        stop = Some(reason);
                        cancelled()
                    }
                }
            };
            // Even a custom executor cannot accidentally orphan a call.
            result.id.clone_from(&call.id);
            result.tool.clone_from(&call.name);
            let size: usize = result.output.attachments.iter().map(|a| a.data.len()).sum();
            if size > remaining {
                result = ToolResult::new(
                    &call.id,
                    &call.name,
                    Err(ToolError::failed(
                        "attachment budget exceeded; read this file in a separate round",
                    )),
                );
            } else {
                remaining -= size;
            }
            self.emit(EventKind::ToolFinished(result.clone()));
            results.push(result);
        }
        let answers = (!results.is_empty()).then(|| Message::answers(results));
        if let Some(message) = &answers {
            self.commit(message.clone());
        }
        if let Some(reason) = stop {
            return Err(reason);
        }
        Ok(Step { assistant, answers })
    }
}

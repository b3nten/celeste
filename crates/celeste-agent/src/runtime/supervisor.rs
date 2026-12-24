use super::*;
use celeste_core::{DeniedBy, Role, ToolCall, ToolContext, ToolResult, ToolSpec};
use celeste_core::{ToolError, ToolOutput};
use instance::{Instance, Summary, alias};
use std::collections::VecDeque;
use std::{collections::BTreeMap, sync::Mutex};
use tokio::sync::{mpsc, oneshot};

// The reply channel is private to the two drivers, never part of a wire event.
pub(super) enum News {
    Event(Box<EventKind>),
    Question(Question),
}

pub(super) struct Question {
    pub child: ThreadId,
    pub text: String,
    pub reply: oneshot::Sender<String>,
    pub delivered: bool,
}

struct Parent {
    child: ThreadId,
    news: mpsc::UnboundedSender<News>,
}

impl Parent {
    async fn ask(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            question: String,
        }
        let args: Args = match &call.arguments {
            serde_json::Value::String(s) => serde_json::from_str(s),
            value => serde_json::from_value(value.clone()),
        }
        .map_err(|e| ToolError::invalid(e.to_string()))?;
        if args.question.trim().is_empty() {
            return Err(ToolError::invalid("question is empty"));
        }
        let (reply, answer) = oneshot::channel();
        self.news
            .send(News::Question(Question {
                child: self.child,
                text: args.question,
                reply,
                delivered: false,
            }))
            .map_err(|_| ToolError::Cancelled)?;
        answer
            .await
            .map(ToolOutput::text)
            .map_err(|_| ToolError::Cancelled)
    }
}

/// Children start with empty history. No tools are delegated unless named.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub task: String,
    pub system: Option<String>,
    pub tools: Vec<String>,
}

impl SpawnSpec {
    pub fn new(task: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            system: None,
            tools: vec![],
        }
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }
}

// Filtering the request alone is insufficient: a provider can still emit a
// call it wasn't offered. Keep the parent's executor (including its policy)
// behind the exact same allowlist used to advertise capabilities.
struct Restricted {
    parent: Arc<dyn ToolExecutor>,
    specs: Vec<ToolSpec>,
    label: Option<String>,
    questions: Option<Parent>,
}

#[async_trait::async_trait]
impl ToolExecutor for Restricted {
    fn specs(&self) -> Vec<ToolSpec> {
        self.specs.clone()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        if !self.specs.iter().any(|s| s.name == call.name) {
            return ToolResult::denied(
                &call.id,
                &call.name,
                DeniedBy::Policy,
                "tool not delegated to this agent",
            );
        }
        if call.name == "ask_parent"
            && let Some(parent) = &self.questions
        {
            return ToolResult::new(&call.id, &call.name, parent.ask(call).await);
        }
        let mut ctx = ctx.clone();
        ctx.subagent.clone_from(&self.label);
        self.parent.execute(call, &ctx).await
    }
}

struct Child {
    // Named instances are controlled by the parent driver. Raw SpawnSpec children
    // keep the existing host-controlled mailbox behaviour.
    instance: Option<Instance>,
    cancel: CancelToken,
    commands: mpsc::UnboundedSender<Command>,
    last: Option<String>,
    raw_pending: usize,
}

impl Child {
    fn busy(&self) -> bool {
        self.instance
            .as_ref()
            .map_or(self.raw_pending > 0, Instance::busy)
    }
}

struct Registry {
    template: Agent,
    // None means this host has never enabled delegation; its executor can
    // still own tools with those names. Some([]) rejects stale spawn calls.
    definitions: Option<Arc<[Subagent]>>,
    next: ThreadId,
    children: BTreeMap<ThreadId, Child>,
    terminal: VecDeque<Summary>,
}

impl Registry {
    fn remember(&mut self, summary: Summary) {
        if self.terminal.len() == 16 {
            self.terminal.pop_front();
        }
        self.terminal.push_back(summary);
    }

    fn at_capacity(&self) -> bool {
        self.children
            .values()
            .filter(|c| c.instance.is_some() && c.busy())
            .count()
            >= self.template.max_subagents
    }
}

#[derive(Clone)]
pub struct Supervisor {
    registry: Arc<Mutex<Registry>>,
    news: mpsc::UnboundedSender<News>,
}

impl Supervisor {
    pub(super) fn new(agent: &Agent, news: mpsc::UnboundedSender<News>) -> Self {
        // A reopened or forked transcript can still mention old instance IDs.
        // Reserve two slots per prior attempt (one for the child, one possible
        // collision with the parent ID). Failed attempts can safely leave gaps.
        let previous = agent
            .history
            .iter()
            .flat_map(|m| m.tool_calls())
            .filter(|c| matches!(c.name.as_str(), "spawn_agent" | "spawn_worker"))
            .count() as u64;
        let mut template = agent.clone();
        template.history = Vec::new();
        template.history_items = History::default();
        template.checkpoint = None;
        template.subagents = Arc::default();
        template.context = None;
        template.models = None;
        Self {
            registry: Arc::new(Mutex::new(Registry {
                template,
                definitions: (agent.worker_tools || !agent.subagents.is_empty())
                    .then(|| agent.subagents.clone()),
                next: ThreadId(1 + 2 * previous),
                children: BTreeMap::new(),
                terminal: VecDeque::new(),
            })),
            news,
        }
    }

    pub(super) fn update(&self, agent: &Agent) {
        let mut reg = self.registry.lock().unwrap();
        reg.template.model = agent.model.clone();
        reg.template.request.reasoning = agent.request.reasoning;
    }

    /// Replace the roles available for future spawns. Live instances keep their
    /// original capabilities, even when their role is no longer advertised.
    pub fn set_subagents(
        &self,
        definitions: impl IntoIterator<Item = Subagent>,
    ) -> Result<(), String> {
        self.prepare_subagents(definitions)?();
        Ok(())
    }

    /// Validate before persisting a selection, then install it without a
    /// second fallible step. The host serializes concurrent configuration writes.
    pub fn prepare_subagents(
        &self,
        definitions: impl IntoIterator<Item = Subagent>,
    ) -> Result<impl FnOnce() + '_, String> {
        let mut agent = self.registry.lock().unwrap().template.clone();
        agent.subagents = definitions.into_iter().collect();
        subagent::validate(&agent)?;
        Ok(move || self.registry.lock().unwrap().definitions = Some(agent.subagents))
    }

    pub(super) fn definitions(&self) -> Option<Arc<[Subagent]>> {
        self.registry.lock().unwrap().definitions.clone()
    }

    pub(super) fn advertised_roles(&self) -> Option<Arc<[Subagent]>> {
        let reg = self.registry.lock().unwrap();
        let roles = reg.definitions.as_ref()?;
        (!roles.is_empty()
            || reg
                .children
                .values()
                .any(|c| c.instance.is_some() && (!reg.template.worker_tools || c.busy())))
        .then(|| roles.clone())
    }

    pub fn spawn(&self, spec: SpawnSpec) -> Result<ThreadId, String> {
        self.start(spec, None)
    }

    pub(super) fn start(
        &self,
        spec: SpawnSpec,
        role: Option<&Subagent>,
    ) -> Result<ThreadId, String> {
        let mut agent = self.registry.lock().unwrap().template.clone();
        if agent.cancel.is_cancelled() {
            return Err("parent stopped".into());
        }
        let mut specs = agent.tools.specs();
        if agent.worker_tools {
            // A worker with no effort configured uses its provider's default.
            agent.request.reasoning = None;
            agent.worker_tools = false;
        }
        let allow = if let Some(definition) = role {
            definition.configure(&mut agent)?;
            definition.tools.as_ref()
        } else {
            Some(&spec.tools)
        };
        if let Some(names) = allow {
            for name in names {
                if !specs.iter().any(|s| s.name == *name) {
                    return Err(format!("parent has no tool {name:?}"));
                }
            }
            specs.retain(|s| names.contains(&s.name));
        }
        if let Some(system) = spec.system {
            agent.request.system = Some(system);
        }
        let mut reg = self.registry.lock().unwrap();
        if let Some(role) = role
            && !reg
                .definitions
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|r| std::ptr::eq(r, role))
        {
            return Err("subagent configuration changed; select an enabled role again".into());
        }
        if role.is_some() && reg.at_capacity() {
            return Err("subagent concurrency limit reached".into());
        }
        if reg.next == agent.id {
            reg.next = reg.next.following();
        }
        let child = reg.next;
        reg.next = child.following();
        let questions = (reg.template.worker_tools && role.is_some()).then(|| {
            specs.push(ToolSpec {
                name: "ask_parent".into(),
                description: "Pause for a reply from the parent agent when missing context or a decision blocks your task. Investigate the workspace first. Ask a specific question; this does not contact the user.".into(),
                schema: serde_json::json!({"type":"object", "properties":{"question":{"type":"string"}}, "required":["question"], "additionalProperties":false}),
            });
            Parent { child, news: self.news.clone() }
        });
        agent.tools = Arc::new(Restricted {
            questions,
            parent: agent.tools,
            specs,
            label: role.map(|r| format!("{} ({})", alias(child), r.name)),
        });
        agent.cancel = agent.cancel.child();
        let cancel = agent.cancel.clone();
        let instance = role.map(|role| Instance::new(role, &agent, &spec.task));
        let mut handle = Thread::spawn(agent.with_id(child));
        reg.children.insert(
            child,
            Child {
                instance,
                cancel,
                commands: handle.commands(),
                last: None,
                raw_pending: 1,
            },
        );
        if role.is_none() {
            let _ = self
                .news
                .send(News::Event(Box::new(EventKind::ChildSpawned { child })));
        }
        handle.say(Message::user(spec.task));
        drop(reg);
        let supervisor = self.clone();
        tokio::spawn(async move {
            let mut error = None;
            let mut reply = None;
            while let Some(event) = handle.next().await {
                if matches!(
                    &event.kind,
                    EventKind::Committed { .. }
                        | EventKind::ToolRequested { .. }
                        | EventKind::ToolFinished(_)
                ) {
                    let mut reg = supervisor.registry.lock().unwrap();
                    if let Some(instance) = reg
                        .children
                        .get_mut(&child)
                        .and_then(|c| c.instance.as_mut())
                    {
                        instance.record(&event.kind);
                    }
                }
                match event.kind {
                    EventKind::Committed { content }
                        if content.role == Role::Assistant && !content.is_tool_use() =>
                    {
                        reply = Some(content.text())
                    }
                    EventKind::Failed { error: reason } => {
                        error = Some(reason);
                        handle.shutdown();
                    }
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => {
                        let mut reg = supervisor.registry.lock().unwrap();
                        let Some(entry) = reg.children.get_mut(&child) else {
                            break;
                        };
                        if entry.instance.is_none() {
                            entry.raw_pending = entry.raw_pending.saturating_sub(1);
                        }
                        if let Some(text) = reply.take().filter(|_| error.is_none()) {
                            entry.last = Some(text.clone());
                            let _ = supervisor
                                .news
                                .send(News::Event(Box::new(EventKind::ChildSaid { child, text })));
                        }
                    }
                    _ => (),
                }
            }
            let mut reg = supervisor.registry.lock().unwrap();
            if let Some(entry) = reg.children.get_mut(&child)
                && entry.instance.is_none()
            {
                entry.raw_pending = 0;
            }
            let _ = supervisor
                .news
                .send(News::Event(Box::new(EventKind::ChildStopped {
                    child,
                    error,
                })));
        });
        Ok(child)
    }

    /// Only the parent mailbox acknowledges named work. An idle child with a
    /// report still in transit must not let the parent finish or miss a wakeup.
    pub(super) fn acknowledge(&self, event: &EventKind) -> Option<Option<Summary>> {
        let mut reg = self.registry.lock().unwrap();
        let child = match event {
            EventKind::ChildSaid { child, .. } | EventKind::ChildStopped { child, .. } => child,
            _ => return Some(None),
        };
        let entry = reg.children.get_mut(child)?;
        let Some(instance) = &mut entry.instance else {
            return Some(None);
        };
        let summary = if let EventKind::ChildStopped { error, .. } = event {
            let status = if error.is_some() { "failed" } else { "closed" };
            let summary = instance.summary(*child).terminal(status);
            reg.children.remove(child);
            reg.remember(summary.clone());
            summary
        } else {
            instance.report(*child)
        };
        Some(Some(summary))
    }

    pub(super) fn active_ids(&self) -> Vec<ThreadId> {
        self.registry
            .lock()
            .unwrap()
            .children
            .iter()
            .filter_map(|(&id, c)| (c.instance.is_some() && c.busy()).then_some(id))
            .collect()
    }

    pub(super) fn live_instances(&self) -> Vec<SubagentInstance> {
        self.registry
            .lock()
            .unwrap()
            .children
            .iter()
            .filter_map(|(&id, child)| {
                let instance = child.instance.as_ref()?;
                let summary = instance.summary(id);
                Some(SubagentInstance {
                    model: instance.model.clone(),
                    id: summary.id,
                    role: summary.name,
                    task: summary.task,
                    running: summary.running,
                    queued: summary.queued,
                })
            })
            .collect()
    }

    pub(super) fn instances(&self) -> Vec<Summary> {
        let reg = self.registry.lock().unwrap();
        reg.children
            .iter()
            .filter_map(|(&id, c)| Some(c.instance.as_ref()?.summary(id)))
            .chain(reg.terminal.iter().cloned())
            .collect()
    }

    pub(super) fn lookup(&self, name: &str) -> Result<ThreadId, String> {
        let reg = self.registry.lock().unwrap();
        let list = if reg.template.worker_tools {
            "list_workers"
        } else {
            "list_agents"
        };
        reg.children
            .iter()
            .find_map(|(&id, c)| {
                (c.instance.is_some() && alias(id).eq_ignore_ascii_case(name)).then_some(id)
            })
            .ok_or_else(|| format!("unknown or closed child {name:?}; use {list}"))
    }

    pub(super) fn inspect(&self, id: ThreadId, detailed: bool) -> Result<String, String> {
        let reg = self.registry.lock().unwrap();
        reg.children
            .get(&id)
            .and_then(|c| c.instance.as_ref())
            .map(|instance| instance.inspect(id, detailed))
            .ok_or_else(|| format!("{} is closed", alias(id)))
    }

    pub(super) fn close_instance(&self, id: ThreadId) -> bool {
        let mut reg = self.registry.lock().unwrap();
        if !reg
            .children
            .get(&id)
            .is_some_and(|entry| entry.instance.is_some())
        {
            return false;
        }
        let entry = reg.children.remove(&id).unwrap();
        reg.remember(entry.instance.unwrap().summary(id).terminal("closed"));
        entry.cancel.cancel();
        let _ = entry.commands.send(Command::Shutdown);
        true
    }

    /// Submit host-controlled work only to raw SpawnSpec conversations. Named
    /// instances belong to a driver turn, including their follow-ups.
    pub fn say(&self, child: ThreadId, text: impl Into<String>) -> bool {
        self.say_message(child, Message::user(text))
    }

    /// Submit a structured message to a raw SpawnSpec conversation.
    pub fn say_message(&self, child: ThreadId, message: Message) -> bool {
        self.enqueue(child, message, false)
    }

    pub(super) fn enqueue(&self, child: ThreadId, message: Message, named: bool) -> bool {
        let mut reg = self.registry.lock().unwrap();
        // Disabling delegation still permits answers to blocked workers, but
        // not new assignments. Answers bypass the work queue entirely.
        if named
            && reg.template.worker_tools
            && reg
                .definitions
                .as_ref()
                .is_some_and(|roles| roles.is_empty())
        {
            return false;
        }
        if reg
            .children
            .get(&child)
            .is_some_and(|c| c.instance.is_some() && !c.busy())
            && reg.at_capacity()
        {
            return false;
        }
        let Some(entry) = reg.children.get_mut(&child) else {
            return false;
        };
        let text = message.text();
        if entry.instance.is_some() != named
            || entry.commands.send(Command::Say { message }).is_err()
        {
            return false;
        }
        if let Some(instance) = &mut entry.instance {
            instance.enqueue(&text);
        } else {
            entry.raw_pending += 1;
        }
        true
    }

    pub fn stop_worker(&self, name: &str) -> Result<(), String> {
        let child = self.lookup(name)?;
        let reg = self.registry.lock().unwrap();
        let entry = reg.children.get(&child).ok_or("worker already stopped")?;
        entry.cancel.cancel();
        let _ = entry.commands.send(Command::Shutdown);
        Ok(())
    }

    pub fn stop(&self, child: ThreadId) -> bool {
        self.registry
            .lock()
            .unwrap()
            .children
            .get(&child)
            .is_some_and(|c| c.commands.send(Command::Shutdown).is_ok())
    }

    pub fn children(&self) -> Vec<ThreadId> {
        self.registry
            .lock()
            .unwrap()
            .children
            .keys()
            .copied()
            .collect()
    }

    pub fn running(&self) -> Vec<ThreadId> {
        self.registry
            .lock()
            .unwrap()
            .children
            .iter()
            .filter_map(|(id, c)| (c.busy()).then_some(*id))
            .collect()
    }

    pub fn last(&self, child: ThreadId) -> Option<String> {
        self.registry
            .lock()
            .unwrap()
            .children
            .get(&child)
            .and_then(|c| c.last.clone())
    }
}

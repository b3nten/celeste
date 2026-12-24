//! A provider-independent loop. `step` runs one completion and answers all its
//! calls; `run` repeats until the model finishes. `Thread` adds a mailbox.
mod compaction;
mod context;
mod delegation;
mod driver;
mod event;
mod history;
mod instance;
mod subagent;
mod supervisor;
mod thread;

pub use compaction::{Checkpoint, CompactionPolicy, Compactor};
pub use context::ContextSource;
pub use event::*;
pub use history::*;
pub use subagent::{Subagent, SubagentContext};
pub use supervisor::{SpawnSpec, Supervisor};
pub use thread::{Thread, ThreadHandle};

use celeste_core::{
    CancelToken, CompletionRequest, Message, Model, ModelSource, Reasoning, ToolExecutor, Toolbox,
};
use std::{sync::Arc, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnLimits {
    pub max_rounds: Option<u32>,
    pub max_duration: Option<Duration>,
}
impl Default for TurnLimits {
    fn default() -> Self {
        Self {
            max_rounds: Some(1024),
            max_duration: Some(Duration::from_secs(600)),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Model(#[from] celeste_core::ModelError),
    #[error(transparent)]
    History(#[from] celeste_core::Broken),
    #[error("compaction failed: {0}")]
    Compaction(String),
    #[error("turn timed out")]
    Timeout,
    #[error("cancelled")]
    Cancelled,
}

/// A reusable configuration. Cloning shares the model and executor, not the
/// transcript that an individual run or spawned thread appends to.
#[derive(Clone)]
pub struct Agent {
    id: ThreadId,
    model: Arc<dyn Model>,
    models: Option<Arc<dyn ModelSource>>,
    tools: Arc<dyn ToolExecutor>,
    subagents: Arc<[Subagent]>,
    worker_tools: bool,
    subagent_context: Option<Arc<dyn SubagentContext>>,
    max_subagents: usize,
    request: CompletionRequest,
    history: Vec<Arc<Message>>,
    history_items: History<()>,
    compactor: Arc<dyn Compactor>,
    context: Option<Arc<dyn ContextSource>>,
    checkpoint: Option<Checkpoint>,
    limits: TurnLimits,
    cancel: CancelToken,
}

pub struct AgentBuilder(Agent);
impl AgentBuilder {
    pub fn system(mut self, system: impl Into<String>) -> Self {
        self.0.request.system = Some(system.into());
        self
    }
    pub fn reasoning(mut self, reasoning: Reasoning) -> Self {
        self.0.request.reasoning = Some(reasoning);
        self
    }
    pub fn tools(mut self, tools: Arc<dyn ToolExecutor>) -> Self {
        self.0.tools = tools;
        self
    }
    /// Enable these named delegates on live threads. One-shot `step` and `run`
    /// have no mailbox and do not advertise delegation tools.
    pub fn subagents(mut self, definitions: impl IntoIterator<Item = Subagent>) -> Self {
        self.0.subagents = definitions.into_iter().collect();
        self
    }
    /// Expose a single explicitly configured role through task-only worker
    /// tools instead of the default named subagent tools.
    pub fn worker_tools(mut self) -> Self {
        self.0.worker_tools = true;
        self
    }
    pub fn subagent_context(mut self, context: Arc<dyn SubagentContext>) -> Self {
        self.0.subagent_context = Some(context);
        self
    }
    /// Concurrently active subagents, excluding idle conversations (default: 6).
    pub fn max_subagents(mut self, limit: usize) -> Self {
        self.0.max_subagents = limit;
        self
    }
    pub fn models(mut self, models: Arc<dyn ModelSource>) -> Self {
        self.0.models = Some(models);
        self
    }
    pub fn compaction(mut self, compactor: impl Compactor + 'static) -> Self {
        self.0.compactor = Arc::new(compactor);
        self
    }
    /// Where the driver gets the facts that change while a thread lives.
    pub fn context(mut self, context: Arc<dyn ContextSource>) -> Self {
        self.0.context = Some(context);
        self
    }
    pub fn limits(mut self, limits: TurnLimits) -> Self {
        self.0.limits = limits;
        self
    }
    pub fn cancel(mut self, cancel: CancelToken) -> Self {
        self.0.cancel = cancel;
        self
    }
    pub fn try_build(self) -> Result<Agent, String> {
        subagent::validate(&self.0)?;
        Ok(self.0)
    }
    /// Panics for invalid subagent definitions. Use `try_build` for user input.
    pub fn build(self) -> Agent {
        self.try_build().expect("invalid agent configuration")
    }
}

#[derive(Debug)]
pub struct Step {
    pub assistant: Message,
    pub answers: Option<Message>,
}
impl Step {
    pub fn is_finished(&self) -> bool {
        self.answers.is_none()
    }
}

#[derive(Debug)]
pub struct Run {
    pub messages: Vec<Arc<Message>>,
    pub history: History<()>,
    pub checkpoint: Option<Checkpoint>,
    pub answer: Message,
    pub rounds: u32,
}
impl Run {
    pub fn text(&self) -> String {
        self.answer.text()
    }
}

impl Agent {
    pub fn new(model: Arc<dyn Model>) -> Self {
        Self {
            id: ThreadId::FIRST,
            model,
            models: None,
            tools: Arc::new(Toolbox::new()),
            subagents: Arc::default(),
            worker_tools: false,
            subagent_context: None,
            max_subagents: 6,
            request: CompletionRequest::default(),
            history: Vec::new(),
            history_items: History::default(),
            compactor: Arc::new(CompactionPolicy::default()),
            context: None,
            checkpoint: None,
            limits: TurnLimits::default(),
            cancel: CancelToken::new(),
        }
    }
    pub fn builder(model: Arc<dyn Model>) -> AgentBuilder {
        AgentBuilder(Self::new(model))
    }
    pub fn with_id(mut self, id: ThreadId) -> Self {
        self.id = id;
        self
    }
    pub fn with_history(mut self, history: impl IntoIterator<Item = Message>) -> Self {
        let messages: Vec<Message> = history.into_iter().collect();
        self.history_items = History::from_messages(messages.clone());
        self.history = messages.into_iter().map(Arc::new).collect();
        self.checkpoint = None;
        self
    }
    /// Restore a conversation from its unified history, deriving the pure model
    /// messages and latest checkpoint from the items.
    pub fn with_transcript(mut self, history: History<()>) -> Self {
        self.history = history.messages().into_iter().map(Arc::new).collect();
        self.checkpoint = history.latest_checkpoint();
        self.history_items = history;
        self
    }
    pub fn with_checkpoint(mut self, checkpoint: Option<Checkpoint>) -> Self {
        self.checkpoint = checkpoint;
        self
    }
    pub fn spawn(self) -> ThreadHandle {
        Thread::spawn(self)
    }

    /// Run one round against the supplied history. The caller owns the
    /// history and may choose whether to append the returned messages.
    pub async fn step(&self, messages: &[Arc<Message>]) -> Result<Step, AgentError> {
        let mut agent = self.clone();
        agent.history = messages.to_vec();
        agent.history_items =
            History::from_messages(messages.iter().map(|message| message.as_ref().clone()));
        agent.checkpoint = None;
        let mut driver = driver::Driver::direct(agent);
        let deadline = self
            .limits
            .max_duration
            .map(|duration| tokio::time::Instant::now() + duration);
        driver.step(deadline).await.map_err(Into::into)
    }
    /// One-shot execution with live progress, without a supervisor or mailbox.
    /// Dropping this future cancels the driver and its running tools.
    pub async fn run_observed(
        self,
        input: Message,
        events: tokio::sync::mpsc::UnboundedSender<EventKind>,
    ) -> Result<Run, AgentError> {
        driver::Driver::direct(self)
            .observed_turn(input, events)
            .await
            .map_err(Into::into)
    }

    pub async fn run(&self, prompt: impl Into<String>) -> Result<Run, AgentError> {
        let mut driver = driver::Driver::direct(self.clone());
        driver
            .turn(Message::user(prompt.into()))
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod compaction_tests;
#[cfg(test)]
mod tests;

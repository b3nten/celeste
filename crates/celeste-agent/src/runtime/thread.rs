use super::{
    Agent, CancelScope, Command, Event, Message, QueueId, SettingsChange, Supervisor, ThreadId,
    driver::{Driver, Mailbox},
};
use tokio::sync::mpsc;

pub struct Thread;

/// A single ordered event reader, with a clonable command sender.
pub struct ThreadHandle {
    id: ThreadId,
    commands: mpsc::UnboundedSender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    supervisor: Supervisor,
}

impl Thread {
    /// Starts a fresh conversation on the current Tokio runtime. Dropping all
    /// command senders, even during a completion, shuts the thread down.
    pub fn spawn(mut agent: Agent) -> ThreadHandle {
        agent.cancel = agent.cancel.child();
        let id = agent.id;
        let (commands, input) = mpsc::unbounded_channel();
        let (output, events) = mpsc::unbounded_channel();
        let (news, children) = mpsc::unbounded_channel();
        let supervisor = Supervisor::new(&agent, news);
        // The live supervisor now owns the replaceable definition set.
        agent.subagents = Default::default();
        let mailbox = Mailbox {
            input,
            output,
            children,
            supervisor: supervisor.clone(),
        };
        tokio::spawn(Driver::actor(agent, mailbox).listen());
        ThreadHandle {
            id,
            commands,
            events,
            supervisor,
        }
    }
}

impl ThreadHandle {
    pub fn id(&self) -> ThreadId {
        self.id
    }

    pub fn supervisor(&self) -> &Supervisor {
        &self.supervisor
    }

    pub fn commands(&self) -> mpsc::UnboundedSender<Command> {
        self.commands.clone()
    }

    pub fn command(&self, command: Command) -> bool {
        self.commands.send(command).is_ok()
    }

    pub fn say(&self, message: Message) -> bool {
        self.command(Command::Say { message })
    }

    pub fn interject(&self, message: Message) -> bool {
        self.command(Command::Interject { message })
    }

    pub fn drop_queued(&self, id: QueueId) -> bool {
        self.command(Command::DropQueued { id })
    }

    pub fn retry(&self) -> bool {
        self.command(Command::Retry)
    }

    pub fn compact(&self, instructions: impl Into<String>) -> bool {
        self.command(Command::Compact {
            instructions: instructions.into(),
        })
    }

    pub fn configure(&self, settings: SettingsChange) -> bool {
        self.command(Command::Configure { settings })
    }

    pub fn cancel(&self, scope: CancelScope) -> bool {
        self.command(Command::Cancel { scope })
    }

    pub fn shutdown(&self) -> bool {
        self.command(Command::Shutdown)
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

//! Background driver for an application-owned realtime conversation.
//! Observers can lag or disappear without blocking tools or the socket.
#[cfg(feature = "audio")]
mod audio;
use crate::{
    Client, Error, ModelConfig, RealtimeOptions, RealtimeState, Result, ServerTool, Voice,
    VoiceEvent,
};
#[cfg(feature = "audio")]
pub use audio::{AudioHandle, AudioOptions};
use celeste_core::{CancelToken, Tool, ToolContext, ToolExecutor, Toolbox};
use celeste_protocol::voice::{Command, Event};
use futures_util::FutureExt;
use std::{collections::HashMap, io, ops::Deref, panic::AssertUnwindSafe, sync::Arc};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
};

const EVENT_CAPACITY: usize = 256;
const MAX_RUNNING: usize = 16;
type Executors = HashMap<String, Arc<dyn ToolExecutor>>;
type Reply = std::result::Result<String, String>;

impl Client {
    /// A text assistant with no tools by default. Unlike `realtime`, this API
    /// services the connection and dispatches registered tools in the background.
    pub fn assistant(&self) -> AssistantBuilder {
        AssistantBuilder {
            client: self.clone(),
            options: Default::default(),
            tools: Vec::new(),
            executors: Vec::new(),
        }
    }
}

#[must_use]
pub struct AssistantBuilder {
    client: Client,
    options: RealtimeOptions,
    tools: Vec<Box<dyn Tool>>,
    executors: Vec<Arc<dyn ToolExecutor>>,
}

impl AssistantBuilder {
    /// Negotiate speech input and output. Device access starts separately via
    /// `Assistant::start_audio`, never as a side effect of connecting.
    #[cfg(feature = "audio")]
    pub fn voice(mut self) -> Self {
        self.options.audio_input = true;
        self.options.audio_output = true;
        self
    }
    pub fn model(mut self, model: ModelConfig) -> Self {
        self.options = self.options.model(model);
        self
    }
    /// Override the model's reasoning preference, regardless of builder order.
    /// Omit `.model()` to keep the server's default router.
    pub fn reasoning(mut self, reasoning: celeste_core::Reasoning) -> Self {
        self.options = self.options.reasoning(reasoning);
        self
    }
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.options.instructions = Some(instructions.into());
        self
    }
    pub fn server_tool(mut self, tool: ServerTool) -> Self {
        self.options.server_tools.insert(tool);
        self
    }
    /// Automatically execute model-requested calls. The tool must validate
    /// arguments and obtain any necessary user consent before taking action.
    pub fn tool(mut self, tool: impl Tool + 'static) -> Self {
        self.tools.push(Box::new(tool));
        self
    }
    /// Expose exactly the specs advertised by an application executor.
    pub fn executor(self, executor: impl ToolExecutor + 'static) -> Self {
        self.shared_executor(Arc::new(executor))
    }
    pub fn shared_executor(mut self, executor: Arc<dyn ToolExecutor>) -> Self {
        self.executors.push(executor);
        self
    }
    pub async fn connect(mut self) -> Result<Assistant> {
        let mut tools = Toolbox::new();
        for tool in self.tools {
            tools.insert(tool).map_err(invalid)?;
        }
        self.executors.push(Arc::new(tools));
        let mut routes = Executors::new();
        for executor in self.executors {
            for spec in executor.specs() {
                if matches!(spec.name.as_str(), "web_fetch" | "web_search")
                    || routes.contains_key(&spec.name)
                {
                    return Err(invalid(format!(
                        "duplicate or reserved tool name: {}",
                        spec.name
                    )));
                }
                routes.insert(spec.name.clone(), executor.clone());
                self.options.tools.push(spec);
            }
        }
        let voice_enabled = self.options.audio_input;
        let voice = self.client.realtime(self.options).await?;
        Ok(Assistant::start(voice, routes, voice_enabled))
    }
}

fn invalid(reason: impl ToString) -> Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason.to_string()).into()
}
fn closed() -> Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "assistant stopped").into()
}

/// Ordered observations, never instructions to execute a tool. Client tool
/// arguments and results are not broadcast to unrelated UI subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AssistantEvent {
    UserTranscript(String),
    SpeechStarted,
    VerbatimStarted {
        id: u64,
    },
    PlaybackStarted {
        id: u64,
    },
    PlaybackFinished {
        id: u64,
    },
    Timing(String),
    ResponseStarted {
        id: u64,
    },
    TextDelta(String),
    ServerTool {
        id: u64,
        name: String,
    },
    ToolStarted {
        request: u64,
        name: String,
    },
    ToolFinished {
        request: u64,
        success: bool,
    },
    ToolCancelled {
        request: u64,
    },
    Interrupted {
        id: u64,
    },
    Done {
        id: u64,
    },
    /// A non-terminal application error from the server.
    Error(String),
    /// This observer fell behind. Its next read resumes at the oldest retained event.
    Lagged(u64),
}

type Observation = std::result::Result<AssistantEvent, Arc<str>>;

pub struct AssistantEvents(broadcast::Receiver<Observation>);
impl AssistantEvents {
    /// `None` after local shutdown. Transport failure is reported once before EOF.
    pub async fn next(&mut self) -> Result<Option<AssistantEvent>> {
        use broadcast::error::RecvError;
        match self.0.recv().await {
            Ok(Ok(event)) => Ok(Some(event)),
            Ok(Err(message)) => Err(io::Error::other(message.to_string()).into()),
            Err(RecvError::Lagged(count)) => Ok(Some(AssistantEvent::Lagged(count))),
            Err(RecvError::Closed) => Ok(None),
        }
    }
}

/// Owns the socket and local tasks. Dropping this owner ends the conversation,
/// even if the application has handed command handles to other components.
pub struct Assistant {
    #[cfg(feature = "audio")]
    port: Option<audio::Port>,
    handle: AssistantHandle,
    events: AssistantEvents,
    task: JoinHandle<()>,
    /// Dropped with the owner; never cloned into handles or subscriptions.
    stop: Option<oneshot::Sender<()>>,
}
impl Assistant {
    #[cfg(feature = "audio")]
    pub async fn start_audio(&self) -> Result<AudioHandle> {
        self.start_audio_with(AudioOptions::default()).await
    }
    #[cfg(feature = "audio")]
    pub async fn start_audio_with(&self, options: AudioOptions) -> Result<AudioHandle> {
        self.port
            .as_ref()
            .ok_or_else(|| invalid("enable .voice() before connecting"))?
            .open(options)
            .await
    }
    fn start(voice: Voice, routes: Executors, voice_enabled: bool) -> Self {
        #[cfg(feature = "audio")]
        let (port, device) = if voice_enabled {
            let (p, d) = audio::channel();
            (Some(p), Some(d))
        } else {
            (None, None)
        };
        #[cfg(not(feature = "audio"))]
        let device = ();
        let tools = Arc::from(voice.tools());
        let (commands, inbox) = mpsc::channel(32);
        let (events, observations) = broadcast::channel(EVENT_CAPACITY);
        let (state, latest) = watch::channel(RealtimeState::default());
        let handle = AssistantHandle {
            voice_enabled,
            commands,
            tools,
            latest,
        };
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = stopped => Ok(()),
                result = drive(voice, routes, inbox, &events, &state,device) => result,
            };
            state.send_replace(RealtimeState::default());
            if let Err(e) = result {
                let _ = events.send(Err(e.to_string().into()));
            }
        });
        Self {
            #[cfg(feature = "audio")]
            port,
            handle,
            events: AssistantEvents(observations),
            task,
            stop: Some(stop),
        }
    }
    pub fn handle(&self) -> AssistantHandle {
        self.handle.clone()
    }
    /// Independent cursor starting at the next event, with a bounded backlog.
    pub fn subscribe(&self) -> AssistantEvents {
        AssistantEvents(self.events.0.resubscribe())
    }
    pub async fn next(&mut self) -> Result<Option<AssistantEvent>> {
        self.events.next().await
    }
    /// Cancel local work and wait for the connection driver to exit. This
    /// cannot roll back effects a local tool has already committed.
    pub async fn close(mut self) {
        self.stop.take();
        let _ = (&mut self.task).await;
    }
}
impl Deref for Assistant {
    type Target = AssistantHandle;
    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

struct Outgoing {
    command: Command,
    written: oneshot::Sender<()>,
}

/// Cheap, clonable command port. Successful sends mean written to the socket,
/// not that the agent has finished or that the server accepted the operation.
#[derive(Clone)]
pub struct AssistantHandle {
    voice_enabled: bool,
    commands: mpsc::Sender<Outgoing>,
    tools: Arc<[String]>,
    latest: watch::Receiver<RealtimeState>,
}
impl AssistantHandle {
    pub fn tools(&self) -> &[String] {
        &self.tools
    }
    pub fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }
    pub fn state(&self) -> RealtimeState {
        if self.is_closed() {
            return RealtimeState::default();
        }
        self.latest.borrow().clone()
    }
    /// Latest activity snapshot, independent of the bounded event stream.
    pub fn watch_state(&self) -> watch::Receiver<RealtimeState> {
        self.latest.clone()
    }
    async fn send(&self, command: Command) -> Result<()> {
        if serde_json::to_vec(&command).map_err(invalid)?.len() > 256 * 1024 {
            return Err(invalid("realtime command exceeds 256 KiB"));
        }
        let (written, ack) = oneshot::channel();
        self.commands
            .send(Outgoing { command, written })
            .await
            .map_err(|_| closed())?;
        ack.await.map_err(|_| closed())
    }
    pub async fn say(&self, text: &str) -> Result<()> {
        if text.trim().is_empty() || text.len() > 65536 {
            return Err(invalid("expected 1..=65536 bytes of nonblank user text"));
        }
        self.send(Command::Say { text: text.into() }).await
    }
    pub async fn set_context(&self, key: &str, value: impl serde::Serialize) -> Result<()> {
        let value = serde_json::to_value(value).map_err(invalid)?;
        self.send(Command::SetContext {
            key: key.into(),
            value,
        })
        .await
    }
    pub async fn remove_context(&self, key: &str) -> Result<()> {
        self.send(Command::RemoveContext { key: key.into() }).await
    }
    pub async fn clear_context(&self) -> Result<()> {
        self.send(Command::ClearContext).await
    }
    pub async fn inform(&self, text: &str) -> Result<()> {
        self.send(Command::Inform { text: text.into() }).await
    }
    pub async fn notify(&self, text: &str) -> Result<()> {
        self.send(Command::Notify { text: text.into() }).await
    }
    pub fn voice_enabled(&self) -> bool {
        self.voice_enabled
    }
    #[cfg(feature = "audio")]
    pub async fn speak(&self, text: &str) -> Result<()> {
        if !self.voice_enabled {
            return Err(invalid("speak requires .voice()"));
        }
        self.send(Command::Speak { text: text.into() }).await
    }
    pub async fn interrupt(&self) -> Result<()> {
        self.send(Command::Interrupt).await
    }
}

#[derive(Default)]
struct Calls {
    tasks: JoinSet<(u64, Reply)>,
    active: HashMap<u64, CancelToken>,
    last: u64,
}
impl Calls {
    fn cancel(&mut self, request: u64) -> bool {
        if let Some(token) = self.active.remove(&request) {
            token.cancel();
            true
        } else {
            false
        }
    }
    fn cancel_all(&mut self) {
        for (_, token) in self.active.drain() {
            token.cancel();
        }
        self.tasks.abort_all();
    }
    fn dispatch(
        &mut self,
        routes: &Executors,
        request: u64,
        call: celeste_core::ToolCall,
    ) -> Result<()> {
        // The server allocates strictly increasing connection-local request IDs.
        // Never re-execute a stale or duplicate request, even after completion.
        if request <= self.last {
            return Err(Error::Protocol);
        }
        self.last = request;
        let executor = routes.get(&call.name).ok_or(Error::Protocol)?.clone();
        if self.tasks.len() >= MAX_RUNNING {
            return Err(invalid("too many concurrent tool calls"));
        }
        let cancel = CancelToken::new();
        self.active.insert(request, cancel.clone());
        self.tasks.spawn(execute(executor, request, call, cancel));
        Ok(())
    }
}
impl Drop for Calls {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

async fn execute(
    executor: Arc<dyn ToolExecutor>,
    request: u64,
    call: celeste_core::ToolCall,
    cancel: CancelToken,
) -> (u64, Reply) {
    let ctx = ToolContext::new(cancel.clone());
    let execution = async {
        let result = executor.execute(&call, &ctx).await;
        if result.id != call.id || result.tool != call.name {
            return Err("Mismatched client tool result; execution outcome uncertain".into());
        }
        // The realtime protocol carries only text. Never forward local file
        // paths, attachments or diffs as a side effect of automatic dispatch.
        if result.is_error() {
            Err(result.output.text)
        } else {
            Ok(result.output.text)
        }
    };
    let reply = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("Tool cancelled".into()),
        result = AssertUnwindSafe(execution).catch_unwind() => result.unwrap_or_else(|_| {
            Err("Client tool panicked; execution outcome uncertain".into())
        }),
    };
    let reply = if serde_json::to_vec(&reply).map_or(true, |bytes| bytes.len() > 240 * 1024) {
        Err("Client tool result too large; the action may have completed. Do not retry automatically.".into())
    } else {
        reply
    };
    (request, reply)
}

async fn drive(
    voice: Voice,
    routes: Executors,
    mut inbox: mpsc::Receiver<Outgoing>,
    events: &broadcast::Sender<Observation>,
    state: &watch::Sender<RealtimeState>,
    #[cfg(feature = "audio")] mut device: Option<audio::Driver>,
    #[cfg(not(feature = "audio"))] _device: (),
) -> Result<()> {
    let (mut tx, mut rx) = voice.split();
    let mut calls = Calls::default();
    loop {
        let observation = tokio::select! {
            input = async {
                #[cfg(feature="audio")]
                if let Some(driver)=&mut device {return driver.recv().await;}
                std::future::pending().await
            } => {
                #[cfg(feature="audio")]
                device.as_mut().unwrap().pump(input,&mut tx,events).await?;
                #[cfg(not(feature="audio"))]
                let _:()=input;
                continue;
            }
            command = inbox.recv() => {
                let Some(out) = command else { return Ok(()) };
                tx.send(&out.command).await?;
                let _ = out.written.send(());
                continue;
            }
            item = calls.tasks.join_next(), if !calls.tasks.is_empty() => {
                let Some(Ok((request, reply))) = item else { continue };
                if calls.active.remove(&request).is_none() { continue; }
                let success = reply.is_ok();
                tx.respond(request, reply).await?;
                AssistantEvent::ToolFinished { request, success }
            }
            incoming = rx.next() => {
                let incoming = incoming?;
                state.send_if_modified(|last| {
                    if last == rx.state() { return false; }
                    last.clone_from(rx.state());
                    true
                });
                let event=match incoming {
                    VoiceEvent::Control(event)=>event,
                    #[cfg(feature="audio")]
                    VoiceEvent::Audio{id,samples}=>{
                        let driver=device.as_mut().ok_or(Error::Protocol)?;
                        if driver.audio(id,samples){
                            tx.interrupt().await?;
                            let _=events.send(Ok(AssistantEvent::Error("Playback queue full; interrupted response".into())));
                        }
                        continue;
                    }
                    #[cfg(not(feature="audio"))]
                    VoiceEvent::Audio{..}=>return Err(Error::Protocol),
                };
                #[cfg(feature="audio")]
                if let Some(driver)=&mut device {
                    if matches!(event,Event::ResponseStarted{..}|Event::VerbatimStarted{..}) && !driver.attached(){
                        tx.interrupt().await?;
                        let _=events.send(Ok(AssistantEvent::Error("Voice output requires an attached audio device".into())));
                    }
                    driver.observe(&event,events)?;
                }
                match event {
                    Event::Transcript{text}=>AssistantEvent::UserTranscript(text),
                    Event::SpeechStarted=>AssistantEvent::SpeechStarted,
                    Event::VerbatimStarted{id}=>AssistantEvent::VerbatimStarted{id},
                    Event::Transcribing | Event::InputMetrics{..} | Event::SegmentMetrics{..} | Event::SegmentEnd{..} =>continue,
                    Event::ResponseStarted { id } => AssistantEvent::ResponseStarted { id },
                    Event::Text { text, .. } => AssistantEvent::TextDelta(text),
                    Event::Tool { id, name } => AssistantEvent::ServerTool { id, name },
                    Event::ToolCall { request, call } => {
                        let name = call.name.clone();
                        calls.dispatch(&routes, request, call)?;
                        AssistantEvent::ToolStarted { request, name }
                    }
                    Event::ToolCancel { request } => {
                        if !calls.cancel(request) { continue; }
                        AssistantEvent::ToolCancelled { request }
                    }
                    Event::Interrupted { id } => {
                        for &request in calls.active.keys() {
                            let _ = events.send(Ok(AssistantEvent::ToolCancelled { request }));
                        }
                        calls.cancel_all();
                        AssistantEvent::Interrupted { id }
                    }
                    Event::Done { id } => AssistantEvent::Done { id },
                    Event::Error { message } => AssistantEvent::Error(message),
                    Event::Activity { .. } => continue,
                    _ => return Err(Error::Protocol),
                }
            }
        };
        let _ = events.send(Ok(observation));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_core::{ToolCall, ToolError, ToolOutput, ToolSpec};
    use serde_json::{Value, json};

    struct Echo;
    #[async_trait::async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo".into(),
                description: "Echo".into(),
                schema: json!({"type":"object"}),
            }
        }
        async fn execute(
            &self,
            args: &Value,
            _: &ToolContext,
        ) -> std::result::Result<ToolOutput, ToolError> {
            if args["wait"] == true {
                std::future::pending::<()>().await;
            }
            Ok(ToolOutput::text("ready"))
        }
    }

    #[tokio::test]
    async fn concurrent_requests_are_correlated_and_cannot_be_replayed() {
        let mut routes = Executors::new();
        routes.insert("echo".into(), Arc::new(Toolbox::new().with(Echo).unwrap()));
        let mut calls = Calls::default();
        calls
            .dispatch(&routes, 1, ToolCall::new("a", "echo", json!({"wait":true})))
            .unwrap();
        let fast = ToolCall::new("b", "echo", json!({}));
        calls.dispatch(&routes, 2, fast.clone()).unwrap();
        let (id, result) =
            tokio::time::timeout(std::time::Duration::from_secs(2), calls.tasks.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert_eq!(id, 2);
        assert_eq!(result.unwrap(), "ready");
        calls.active.remove(&id);
        assert!(calls.dispatch(&routes, 2, fast).is_err());
        assert!(calls.cancel(1));
        assert!(!calls.cancel(1));
        assert!(calls.tasks.join_next().await.unwrap().unwrap().1.is_err());
    }
}

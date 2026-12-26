//! An authenticated socket owns one ephemeral agent. Text uses no speech models.
#[cfg(feature = "voice")]
mod audio;
pub(crate) mod context;
mod delivery;
mod remote;
#[cfg(feature = "voice")]
mod render;
use crate::{sessions::Sessions, voice_agent};
use axum::{
    Extension,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use celeste_agent::{CancelScope, EventKind, ThreadHandle, TurnOutcome};
use celeste_core::Delta;
use celeste_protocol::voice::{Activity, Command, Event, RealtimeOptions, ServerTool};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::{Instant, timeout},
};

pub(crate) struct Service {
    #[cfg(feature = "voice")]
    speech: tokio::sync::OnceCell<Arc<celeste_voice::Speech>>,
    #[cfg(feature = "voice")]
    turns: Arc<celeste_voice::turn::SmartTurns>,
    capacity: Semaphore,
}
impl Default for Service {
    fn default() -> Self {
        Self {
            #[cfg(feature = "voice")]
            speech: Default::default(),
            #[cfg(feature = "voice")]
            turns: Default::default(),
            capacity: Semaphore::new(4),
        }
    }
}

pub(crate) async fn upgrade(
    State(sessions): State<Arc<Sessions>>,
    Extension(service): Extension<Arc<Service>>,
    Extension(permit): Extension<Arc<OwnedSemaphorePermit>>,
    Extension(mut shutdown): Extension<watch::Receiver<()>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.max_frame_size(256*1024).max_message_size(256*1024).on_upgrade(move |mut socket| async move {
        let _permit = permit;
        tokio::select! {
            _ = shutdown.changed() => (),
            result = run(&mut socket, &sessions, &service) => {
                if let Err(err) = result {
                    let _ = control(&mut socket, Event::Error { message: err.to_string() }).await;
                }
            }
        }
    })
}

#[cfg(feature = "voice")]
enum Piece {
    Pcm(Vec<u8>),
    Marker(String),
    Milestone(Event),
}

struct ResponseState {
    id: u64,
    start: Instant,
    generating: bool,
    text_bytes: usize,
    #[cfg(feature = "voice")]
    sent_audio: bool,
}

struct Conversation {
    agent: ThreadHandle,
    remote: Arc<remote::Remote>,
    playback: delivery::Playback,
    response: Option<ResponseState>,
    serial: u64,
    tracked: bool,
    #[cfg(feature = "voice")]
    extended: bool,
    #[cfg(feature = "voice")]
    output: Option<Arc<celeste_voice::Speech>>,
    #[cfg(feature = "voice")]
    audio: Option<audio::ResponseAudio>,
}
impl Drop for Conversation {
    fn drop(&mut self) {
        self.agent.shutdown();
        self.remote.close();
    }
}

impl Conversation {
    async fn interrupt(&mut self, ws: &mut WebSocket) -> io::Result<()> {
        #[cfg(feature = "voice")]
        self.audio.take();
        let active = self.response.take().map(|r| {
            if r.generating {
                self.agent.cancel(CancelScope::Turn);
            }
            r.id
        });
        if let Some(id) = self.playback.interrupt().or(active) {
            self.remote.cancel_pending();
            control(ws, Event::Interrupted { id }).await?;
        }
        Ok(())
    }
    fn say(&mut self, message: celeste_core::Message) -> io::Result<()> {
        if !self.agent.say(message) {
            return Err(io::Error::other("realtime agent stopped"));
        }
        Ok(())
    }
    async fn done(&mut self, ws: &mut WebSocket) -> io::Result<()> {
        self.playback.done();
        #[cfg(feature = "voice")]
        self.audio.take();
        if let Some(reply) = self.response.take() {
            control(ws, Event::Done { id: reply.id }).await?;
        }
        Ok(())
    }
    async fn activity(&self, ws: &mut WebSocket, activity: Activity) -> io::Result<()> {
        if self.tracked
            && let Some(r) = &self.response
        {
            control(
                ws,
                Event::Activity {
                    id: r.id,
                    activity,
                    elapsed_ms: r.start.elapsed().as_millis() as u64,
                },
            )
            .await?;
        }
        Ok(())
    }
    async fn begin(
        &mut self,
        ws: &mut WebSocket,
        message: celeste_core::Message,
    ) -> io::Result<()> {
        self.say(message)?;
        self.start_response(ws, false).await
    }
    #[cfg(feature = "voice")]
    async fn speak(&mut self, ws: &mut WebSocket, text: String) -> io::Result<()> {
        self.start_response(ws, true).await?;
        let audio = self
            .audio
            .as_mut()
            .ok_or_else(|| io::Error::other("audio output disabled"))?;
        audio.verbatim(&text)?;
        control(
            ws,
            Event::Text {
                id: self.serial,
                text,
            },
        )
        .await
    }
    async fn start_response(&mut self, ws: &mut WebSocket, direct: bool) -> io::Result<()> {
        self.serial += 1;
        let id = self.serial;
        let start = Instant::now();
        #[cfg(feature = "voice")]
        if let Some(speech) = &self.output {
            if self.tracked {
                if direct {
                    self.playback.start_direct(id);
                } else {
                    self.playback.start(id);
                }
            }
            self.audio = Some(audio::ResponseAudio::new(
                id,
                speech.clone(),
                self.tracked,
                self.extended,
                start,
            ));
        }
        self.response = Some(ResponseState {
            id,
            start,
            generating: !direct,
            text_bytes: 0,
            #[cfg(feature = "voice")]
            sent_audio: false,
        });
        control(
            ws,
            if direct {
                Event::VerbatimStarted { id }
            } else {
                Event::ResponseStarted { id }
            },
        )
        .await
    }
    async fn model(&mut self, ws: &mut WebSocket, kind: EventKind) -> io::Result<()> {
        if let EventKind::Failed { error } = kind {
            return control(ws, Event::Error { message: error }).await;
        }
        let Some(r) = &mut self.response else {
            return Ok(());
        };
        let id = r.id;
        match kind {
            EventKind::Delta {
                delta: Delta::Text { text, .. },
            } => {
                let first = r.text_bytes == 0 && !text.is_empty();
                r.text_bytes += text.len();
                if first {
                    self.activity(ws, Activity::FirstText).await?;
                }
                #[cfg(feature = "voice")]
                if let Some(audio) = &mut self.audio {
                    audio.push(&text)?;
                }
                control(ws, Event::Text { id, text }).await?;
            }
            EventKind::ToolRequested { call } => {
                #[cfg(feature = "voice")]
                if let Some(audio) = &mut self.audio {
                    audio.tool_started()?;
                }
                // Client requests have their own ToolCall event and request ID.
                // Never classify them as a server/web operation in SDK state.
                if !matches!(call.name.as_str(), "web_fetch" | "web_search") {
                    return Ok(());
                }
                self.activity(ws, Activity::ToolStarted { call_id: call.id })
                    .await?;
                control(
                    ws,
                    Event::Tool {
                        id,
                        name: call.name,
                    },
                )
                .await?;
            }
            EventKind::ToolFinished(result) => {
                #[cfg(feature = "voice")]
                if let Some(audio) = &mut self.audio {
                    audio.tool_finished();
                }
                self.activity(ws, Activity::ToolFinished { call_id: result.id })
                    .await?
            }
            EventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
                ..
            } => {
                r.generating = false;
                self.activity(ws, Activity::GenerationFinished).await?;
                #[cfg(feature = "voice")]
                if let Some(audio) = &mut self.audio {
                    return audio.finish();
                }
                self.done(ws).await?;
            }
            EventKind::TurnFinished { .. } => {
                r.generating = false;
                self.interrupt(ws).await?;
            }
            _ => (),
        }
        Ok(())
    }
    #[cfg(feature = "voice")]
    async fn piece(&mut self, ws: &mut WebSocket, piece: Option<Piece>) -> io::Result<()> {
        match piece {
            Some(Piece::Pcm(bytes)) => {
                send(ws, Message::Binary(bytes.into())).await?;
                if let Some(reply) = &mut self.response
                    && !reply.sent_audio
                {
                    reply.sent_audio = true;
                    self.activity(ws, Activity::FirstAudioSent).await?;
                }
            }
            Some(Piece::Marker(phrase)) => {
                let segment = self.playback.sent(phrase);
                control(
                    ws,
                    Event::SegmentEnd {
                        id: self.serial,
                        segment,
                    },
                )
                .await?;
            }
            Some(Piece::Milestone(event)) => control(ws, event).await?,
            None => self.done(ws).await?,
        }
        Ok(())
    }
}

enum AppAction {
    Notify(String),
    #[cfg(feature = "voice")]
    Speak(String),
}

async fn run(ws: &mut WebSocket, sessions: &Sessions, service: &Service) -> io::Result<()> {
    let Some(Ok(Message::Text(start))) = timeout(Duration::from_secs(10), ws.recv()).await? else {
        return Err(io::Error::other("expected realtime configuration"));
    };
    let legacy = |web| RealtimeOptions {
        audio_input: true,
        audio_output: true,
        server_tools: if web {
            [ServerTool::WebFetch, ServerTool::WebSearch].into()
        } else {
            Default::default()
        },
        ..Default::default()
    };
    let (mut options, tracked, extended) = match serde_json::from_str(&start)? {
        Command::Open { options } => (options, true, true),
        Command::Start { web } => (legacy(web), false, false),
        Command::StartTracked { web } => (legacy(web), true, false),
        _ => return Err(io::Error::other("expected realtime configuration")),
    };
    let audio_requested = options.audio_input || options.audio_output;
    if audio_requested && !cfg!(feature = "voice") {
        return Err(io::Error::other("server built without --features voice"));
    }
    let _slot = if audio_requested {
        Some(
            service
                .capacity
                .try_acquire()
                .map_err(|_| io::Error::other("voice service busy"))?,
        )
    } else {
        None
    };
    let (tx, mut callbacks) = mpsc::channel(32);
    let remote = Arc::new(remote::Remote::new(std::mem::take(&mut options.tools), tx)?);
    let context = Arc::new(context::ApplicationContext::default());
    let (agent, tools) =
        voice_agent::configure(&sessions.server, &options, remote.clone(), context.clone())?;
    #[cfg(feature = "voice")]
    let speech = if audio_requested {
        Some(audio::load(&service.speech, sessions).await?)
    } else {
        None
    };
    #[cfg(feature = "voice")]
    let mut mic = if options.audio_input {
        Some(audio::listen(speech.clone().unwrap(), service.turns.clone(), extended).await?)
    } else {
        None
    };
    let mut state = Conversation {
        agent: agent.spawn(),
        remote,
        playback: Default::default(),
        response: None,
        serial: 0,
        tracked,
        #[cfg(feature = "voice")]
        extended,
        #[cfg(feature = "voice")]
        output: speech.filter(|_| options.audio_output),
        #[cfg(feature = "voice")]
        audio: None,
    };
    control(ws, Event::Ready { tools }).await?;
    // Bound submitted turns even though the underlying agent has an unbounded mailbox.
    let mut outstanding = false;
    let mut replacement = None;
    let mut actions = std::collections::VecDeque::new();
    let mut listening = false;
    loop {
        let mut input = None;
        tokio::select! {
            msg=ws.recv()=>match msg {
                None|Some(Ok(Message::Close(_)))=>return Ok(()),
                Some(Ok(Message::Ping(_)|Message::Pong(_)))=>(),
                Some(Ok(Message::Text(text)))=>match serde_json::from_str(&text)? {
                    Command::Played{id,segment} if tracked && options.audio_output=>state.playback.played(id,segment)?,
                    Command::ToolResult{request,result} if extended=>{state.remote.resolve(request,result);}
                    Command::Say{text} if extended && !text.trim().is_empty() && text.len()<=65536=>{
                        state.interrupt(ws).await?;
                        input=Some(text);
                    }
                    Command::Interrupt if extended=>{replacement=None;actions.clear();state.interrupt(ws).await?;}
                    Command::SetContext{key,value} if extended=>{
                        if let Err(message)=context.set(key,value){control(ws,Event::Error{message:message.into()}).await?;}
                    }
                    Command::RemoveContext{key} if extended=>context.remove(&key),
                    Command::ClearContext if extended=>context.clear(),
                    Command::Inform{text} if extended=>{
                        if let Err(message)=context.inform(text){control(ws,Event::Error{message:message.into()}).await?;}
                    }
                    command @ (Command::Notify{..}|Command::Speak{..}) if extended=>{
                        let action=match command {
                            Command::Notify{text} if !text.trim().is_empty() && text.len()<=16384=>Ok(AppAction::Notify(text)),
                            Command::Speak{..} if !options.audio_output=>Err("speak requires audio_output"),
                            #[cfg(feature="voice")]
                            Command::Speak{text} if text.chars().any(char::is_alphanumeric) && text.len()<=16384=>Ok(AppAction::Speak(text)),
                            _=>Err("expected nonempty application text of at most 16 KiB"),
                        };
                        match action {
                            Ok(item) if actions.len()<8=>actions.push_back(item),
                            Ok(_)=>control(ws,Event::Error{message:"application queue full".into()}).await?,
                            Err(message)=>control(ws,Event::Error{message:message.into()}).await?,
                        }
                    }
                    _=>return Err(io::Error::other("invalid realtime command")),
                },
                #[cfg(feature="voice")]
                Some(Ok(Message::Binary(frame))) if mic.is_some()=>{
                    let samples=celeste_protocol::voice::decode_input(&frame).ok_or_else(||io::Error::other("expected a 512-sample PCM16 frame"))?;
                    mic.as_ref().unwrap().0.try_send(samples).map_err(|_|io::Error::other("voice input overrun or listener unavailable"))?;
                }
                _=>return Err(io::Error::other("unexpected realtime frame")),
            },
            Some(event)=callbacks.recv()=>{
                if let Event::ToolCall{request,..}=&event && (!state.remote.pending(*request) || state.response.is_none()) {continue;}
                control(ws,event).await?;
            }
            event=state.agent.next()=>{
                let kind=event.ok_or_else(||io::Error::other("realtime agent stopped"))?.kind;
                let finished=matches!(kind,EventKind::TurnFinished{..});
                state.model(ws,kind).await?;
                if finished {outstanding=false;input=replacement.take();}
            }
            event=async {
                #[cfg(feature="voice")]
                if let Some((_,events))=&mut mic { return events.recv().await; }
                std::future::pending::<Option<io::Result<Event>>>().await
            }=>{
                let event=event.ok_or_else(||io::Error::other("speech listener stopped"))??;
                match &event {
                    Event::SpeechStarted=>{listening=true;state.interrupt(ws).await?;}
                    Event::Transcribing=>listening=true,
                    Event::Transcript{text} if text.is_empty()=>listening=false,
                    Event::Transcript{text}=>{
                        listening=false;
                        // A typed turn may have started while Parakeet was busy.
                        state.interrupt(ws).await?;
                        input=Some(text.clone());
                    }
                    _=>()
                }
                if !matches!(&event, Event::Transcript{text} if text.is_empty()) {
                    control(ws,event).await?;
                }
            }
            piece=async {
                #[cfg(feature="voice")]
                if let Some(audio)=&mut state.audio {return audio.next().await;}
                std::future::pending().await
            }=>{
                #[cfg(feature="voice")]
                state.piece(ws,piece?).await?;
                #[cfg(not(feature="voice"))]
                let _:()=piece;
            }
        }
        if let Some(text) = input {
            if outstanding {
                if replacement.is_some() {
                    return Err(io::Error::other("too many concurrent realtime inputs"));
                }
                replacement = Some(text);
            } else {
                let message = state.playback.input(&text);
                state.begin(ws, message).await?;
                outstanding = true;
            }
        }
        // App events must not barge in, including between Done and final Played.
        if !outstanding
            && !listening
            && state.response.is_none()
            && !state.playback.busy()
            && let Some(action) = actions.pop_front()
        {
            match action {
                AppAction::Notify(text) => {
                    let message = state.playback.notification(&text);
                    state.begin(ws, message).await?;
                    outstanding = true;
                }
                #[cfg(feature = "voice")]
                AppAction::Speak(text) => state.speak(ws, text).await?,
            }
        }
    }
}

async fn control(ws: &mut WebSocket, event: Event) -> io::Result<()> {
    send(ws, Message::Text(serde_json::to_string(&event)?.into())).await
}
async fn send(ws: &mut WebSocket, message: Message) -> io::Result<()> {
    timeout(Duration::from_secs(3), ws.send(message))
        .await?
        .map_err(io::Error::other)
}

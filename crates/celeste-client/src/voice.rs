//! Authenticated voice WebSocket. Control messages are JSON text frames;
//! audio is PCM16 little-endian binary.
//!
//! [`Client::voice`] is the low-level connection: split it and exchange
//! [`Command`] and [`VoiceEvent`] values directly. [`Client::realtime`] is the
//! SDK entry point for an embeddable realtime agent: it sends
//! [`Command::Open`], waits for `Ready`, exposes the actual tools, and tracks
//! concurrent activity in [`RealtimeState`]. Playback remains device owned.
use crate::{
    Client, Error, Result,
    connection::{Driver, Reply},
};
use celeste_protocol::{
    MAX_FRAME,
    voice::{
        Activity, Command, Event, INPUT_SAMPLES, PATH, RealtimeOptions, decode_output, encode_input,
    },
};
use futures_util::{
    Sink, SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use hyper::{Method, upgrade::Upgraded};
use hyper_util::rt::TokioIo;
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message as WireMessage,
        protocol::{Role, WebSocketConfig},
    },
};

type Socket = WebSocketStream<TokioIo<Upgraded>>;

/// An event from the voice session: either a JSON control event or a chunk of
/// synthesized audio tagged with its response id.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    Control(Event),
    Audio { id: u64, samples: Vec<f32> },
}

/// Concurrent activity for one realtime session, derived from the events read
/// by [`VoiceReceiver::next`]. Each activity is independent so listening,
/// generating, synthesizing, transmitting and pending tools can overlap.
///
/// Playback progress is owned by the device that renders audio and is never
/// tracked here. Only flags and ids are stored: no transcript text, audio
/// samples, tool arguments, instructions or error text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RealtimeState {
    /// Server voice activity detection has heard speech that has not been
    /// endpointed yet.
    pub speech: bool,
    /// An endpointed utterance is being transcribed.
    pub transcribing: bool,
    /// Response ids whose model generation is still in progress.
    pub generating: BTreeSet<u64>,
    /// Response ids with phrase synthesis in progress.
    pub synthesizing: BTreeSet<u64>,
    /// Response ids whose audio is still being transmitted. `Done` means end
    /// of transmission, not end of playback.
    pub transmitting: BTreeSet<u64>,
    /// Client tool request ids announced by `ToolCall` and not yet resolved
    /// by the matching `ToolFinished` activity, cancelled by `ToolCancel`, or
    /// cleared when their response ends.
    pub pending_tools: BTreeSet<u64>,
    /// Server-owned/web tool call ids currently executing, separate from
    /// client-dispatched `pending_tools`.
    pub server_tools: BTreeSet<String>,
}

impl RealtimeState {
    pub fn is_generating(&self) -> bool {
        !self.generating.is_empty()
    }

    pub fn is_synthesizing(&self) -> bool {
        !self.synthesizing.is_empty()
    }

    pub fn is_transmitting(&self) -> bool {
        !self.transmitting.is_empty()
    }

    pub fn has_pending_tools(&self) -> bool {
        !self.pending_tools.is_empty()
    }

    pub fn has_server_tools(&self) -> bool {
        !self.server_tools.is_empty()
    }

    /// No input, response, transmission or tool activity is in progress.
    pub fn is_idle(&self) -> bool {
        !self.speech
            && !self.transcribing
            && self.generating.is_empty()
            && self.synthesizing.is_empty()
            && self.transmitting.is_empty()
            && self.pending_tools.is_empty()
            && self.server_tools.is_empty()
    }
}

/// Tracks activity by response, segment and request id so late or duplicate
/// events cannot resurrect finished work or clear a newer response.
#[derive(Default)]
struct Tracker {
    state: RealtimeState,
    active: BTreeSet<u64>,
    ended_through: u64,
    segments: BTreeMap<u64, BTreeSet<u64>>,
    /// Server/web tool call id -> response id, for separate server tool state.
    server_calls: BTreeMap<String, u64>,
    /// Pending client model call id -> (request id, response id). Used to clear
    /// pending activity on `ToolFinished`; tool arguments are never retained.
    tool_calls: BTreeMap<String, (u64, Option<u64>)>,
    closed_tools_through: u64,
    speech_seq: u64,
    transcribing_seq: Option<u64>,
}

impl Tracker {
    fn observe(&mut self, event: &Event) {
        match event {
            Event::SpeechStarted => {
                self.state.speech = true;
                self.speech_seq = self.speech_seq.wrapping_add(1);
            }
            Event::Transcribing => {
                self.state.speech = false;
                self.state.transcribing = true;
                self.transcribing_seq = Some(self.speech_seq);
            }
            Event::Transcript { .. } => {
                // A transcript for an utterance that was superseded by a new
                // speech onset must not clear the new speech activity.
                if self.transcribing_seq.is_none() || self.transcribing_seq == Some(self.speech_seq)
                {
                    self.state.speech = false;
                }
                self.state.transcribing = false;
                self.transcribing_seq = None;
            }
            Event::InputMetrics { .. } => {
                // Inference for the input pipeline has finished. Keep speech
                // untouched: a new utterance may already be underway. Only
                // forget the utterance marker when no newer speech superseded it.
                self.state.transcribing = false;
                if self.transcribing_seq == Some(self.speech_seq) {
                    self.transcribing_seq = None;
                }
            }
            Event::VerbatimStarted { id } => {
                if *id > self.ended_through {
                    self.active.insert(*id);
                }
            }
            Event::ResponseStarted { id } => {
                if *id <= self.ended_through || !self.active.insert(*id) {
                    return;
                }
                self.state.generating.insert(*id);
            }
            Event::Text { .. } | Event::Tool { .. } | Event::Ready { .. } | Event::Error { .. } => {
            }
            Event::ToolCall { request, call } => {
                // Never retain the call arguments (they can contain secrets).
                if *request <= self.closed_tools_through {
                    return;
                }
                self.state.pending_tools.insert(*request);
                self.tool_calls
                    .retain(|_, (pending, _)| *pending != *request);
                let previous = self
                    .tool_calls
                    .insert(call.id.clone(), (*request, self.active.last().copied()));
                if let Some((previous, _)) = previous
                    && previous != *request
                {
                    self.close_tool(previous);
                }
            }
            Event::ToolCancel { request } => {
                self.close_tool(*request);
            }
            Event::Activity { id, activity, .. } => {
                if !self.active.contains(id) {
                    return;
                }
                match activity {
                    Activity::GenerationFinished => {
                        self.state.generating.remove(id);
                    }
                    Activity::SynthesisStarted { segment } => {
                        self.segments.entry(*id).or_default().insert(*segment);
                        self.state.synthesizing.insert(*id);
                    }
                    Activity::SynthesisFinished { segment } => {
                        self.finish_segment(*id, *segment);
                    }
                    Activity::FirstAudioSent => {
                        self.state.transmitting.insert(*id);
                    }
                    Activity::ToolStarted { call_id } => {
                        self.server_calls.insert(call_id.clone(), *id);
                        self.state.server_tools.insert(call_id.clone());
                    }
                    Activity::ToolFinished { call_id } => {
                        if let Some((request, _)) = self.tool_calls.remove(call_id) {
                            self.close_tool(request);
                        }
                        self.server_calls.remove(call_id);
                        self.sync_server_tools();
                    }
                    Activity::FirstText | Activity::FirstPhraseQueued => {}
                }
            }
            Event::SegmentEnd { id, segment } => {
                if !self.active.contains(id) {
                    return;
                }
                self.finish_segment(*id, *segment);
                // Audio has been sent for this segment and transmission stays
                // active until `Done` or `Interrupted`.
                self.state.transmitting.insert(*id);
            }
            Event::SegmentMetrics { id, segment, .. } => {
                if !self.active.contains(id) {
                    return;
                }
                self.finish_segment(*id, *segment);
            }
            Event::Interrupted { id } | Event::Done { id } => {
                self.end(*id);
            }
        }
    }

    fn observe_audio(&mut self, id: u64) {
        if self.active.contains(&id) {
            self.state.transmitting.insert(id);
        }
    }

    fn finish_segment(&mut self, id: u64, segment: u64) {
        let Some(segments) = self.segments.get_mut(&id) else {
            self.state.synthesizing.remove(&id);
            return;
        };
        segments.remove(&segment);
        if segments.is_empty() {
            self.segments.remove(&id);
            self.state.synthesizing.remove(&id);
        }
    }

    fn close_tool(&mut self, request: u64) {
        self.state.pending_tools.remove(&request);
        self.tool_calls
            .retain(|_, (pending, _)| *pending != request);
        self.closed_tools_through = self.closed_tools_through.max(request);
    }

    fn sync_server_tools(&mut self) {
        self.state.server_tools = self.server_calls.keys().cloned().collect();
    }

    fn end(&mut self, id: u64) {
        self.active.remove(&id);
        self.ended_through = self.ended_through.max(id);
        self.segments.remove(&id);
        self.server_calls.retain(|_, response| *response != id);
        self.sync_server_tools();
        let pending: Vec<u64> = self
            .tool_calls
            .values()
            .filter(|(_, response)| response.is_none() || *response == Some(id))
            .map(|(request, _)| *request)
            .collect();
        for request in pending {
            self.close_tool(request);
        }
        self.state.generating.remove(&id);
        self.state.synthesizing.remove(&id);
        self.state.transmitting.remove(&id);
    }
}

/// An authenticated voice WebSocket. [`Voice::split`] yields independent send
/// and receive halves; the connection driver stays alive until both are gone.
pub struct Voice {
    stream: Socket,
    driver: Arc<Driver>,
    tools: Arc<[String]>,
}

impl Voice {
    /// Tools reported by the server's `Ready` event. [`Client::realtime`]
    /// waits for `Ready`, so this is the actual tool list; a low-level
    /// [`Client::voice`] connection starts empty.
    pub fn tools(&self) -> &[String] {
        &self.tools
    }

    pub fn split(self) -> (VoiceSender, VoiceReceiver) {
        let Voice {
            stream,
            driver,
            tools,
        } = self;
        let (sink, stream) = stream.split();
        (
            VoiceSender {
                sink,
                _driver: driver.clone(),
                tools,
            },
            VoiceReceiver {
                stream,
                _driver: driver,
                tracker: Tracker::default(),
            },
        )
    }

    async fn write_command(&mut self, command: &Command) -> Result<()> {
        write_command(&mut self.stream, command).await
    }

    async fn read_event(&mut self) -> Result<VoiceEvent> {
        loop {
            let frame = self
                .stream
                .next()
                .await
                .ok_or_else(eof)?
                .map_err(io::Error::other)?;
            if let Some(event) = parse_frame(frame)? {
                return Ok(event);
            }
        }
    }
}

/// Writes control commands and input audio to a voice session.
pub struct VoiceSender {
    sink: SplitSink<Socket, WireMessage>,
    _driver: Arc<Driver>,
    tools: Arc<[String]>,
}

impl VoiceSender {
    /// The tools reported by the server's `Ready` event for this session.
    pub fn tools(&self) -> &[String] {
        &self.tools
    }

    pub async fn send(&mut self, command: &Command) -> Result<()> {
        write_command(&mut self.sink, command).await
    }

    /// Send user text without microphone input.
    pub async fn say(&mut self, text: &str) -> Result<()> {
        self.send(&Command::Say {
            text: text.to_owned(),
        })
        .await
    }

    /// Replace a JSON value without appending a message or starting a turn.
    pub async fn set_context(&mut self, key: &str, value: impl serde::Serialize) -> Result<()> {
        let value = serde_json::to_value(value).map_err(|_| Error::Protocol)?;
        self.send(&Command::SetContext {
            key: key.into(),
            value,
        })
        .await
    }

    pub async fn remove_context(&mut self, key: &str) -> Result<()> {
        self.send(&Command::RemoveContext { key: key.into() }).await
    }

    /// Forget all live context, including recent silent updates.
    pub async fn clear_context(&mut self) -> Result<()> {
        self.send(&Command::ClearContext).await
    }

    /// Keep a recent application event in the context without initiating inference.
    pub async fn inform(&mut self, text: &str) -> Result<()> {
        self.send(&Command::Inform { text: text.into() }).await
    }

    /// Queue an application event for an agent response when idle.
    pub async fn notify(&mut self, text: &str) -> Result<()> {
        self.send(&Command::Notify { text: text.into() }).await
    }

    /// Queue direct speech without a model call or transcript entry. Requires audio output.
    pub async fn speak(&mut self, text: &str) -> Result<()> {
        self.send(&Command::Speak { text: text.into() }).await
    }

    /// Interrupt current speech generation/transmission and discard queued notifications.
    pub async fn interrupt(&mut self) -> Result<()> {
        self.send(&Command::Interrupt).await
    }

    /// Answer a client tool call previously delivered as `Event::ToolCall`.
    pub async fn respond(
        &mut self,
        request: u64,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        self.send(&Command::ToolResult { request, result }).await
    }

    pub async fn audio(&mut self, samples: &[f32]) -> Result<()> {
        write_audio(&mut self.sink, samples).await
    }
}

/// Reads control events and synthesized audio from a voice session.
pub struct VoiceReceiver {
    stream: SplitStream<Socket>,
    _driver: Arc<Driver>,
    tracker: Tracker,
}

impl VoiceReceiver {
    /// Current concurrent activity, updated from the events returned by
    /// [`VoiceReceiver::next`]. Contains only flags and ids.
    pub fn state(&self) -> &RealtimeState {
        &self.tracker.state
    }

    pub async fn next(&mut self) -> Result<VoiceEvent> {
        loop {
            let frame = self
                .stream
                .next()
                .await
                .ok_or_else(eof)?
                .map_err(io::Error::other)?;
            let Some(event) = parse_frame(frame)? else {
                continue;
            };
            match &event {
                VoiceEvent::Control(control) => self.tracker.observe(control),
                VoiceEvent::Audio { id, .. } => self.tracker.observe_audio(*id),
            }
            return Ok(event);
        }
    }
}

fn eof() -> Error {
    Error::Io(io::Error::from(io::ErrorKind::UnexpectedEof))
}

fn parse_frame(frame: WireMessage) -> Result<Option<VoiceEvent>> {
    match frame {
        WireMessage::Text(text) => {
            if text.len() > MAX_FRAME {
                return Err(Error::Protocol);
            }
            let event = serde_json::from_str(&text).map_err(|_| Error::Protocol)?;
            Ok(Some(VoiceEvent::Control(event)))
        }
        WireMessage::Binary(bytes) => {
            let (id, samples) = decode_output(&bytes).ok_or(Error::Protocol)?;
            Ok(Some(VoiceEvent::Audio { id, samples }))
        }
        WireMessage::Ping(_) | WireMessage::Pong(_) => Ok(None),
        WireMessage::Close(_) => Err(eof()),
        _ => Err(Error::Protocol),
    }
}

async fn write_command<S>(sink: &mut S, command: &Command) -> Result<()>
where
    S: Sink<WireMessage> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    let text = serde_json::to_string(command).map_err(|_| Error::Protocol)?;
    if text.len() > MAX_FRAME {
        return Err(Error::Server("command exceeds size limit".into()));
    }
    send_frame(sink, WireMessage::Text(text.into())).await
}

async fn write_audio<S>(sink: &mut S, samples: &[f32]) -> Result<()>
where
    S: Sink<WireMessage> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    if samples.len() != INPUT_SAMPLES {
        return Err(Error::Server(format!(
            "audio must contain exactly {INPUT_SAMPLES} samples"
        )));
    }
    let bytes = encode_input(samples)
        .ok_or_else(|| Error::Server("audio samples are not encodable".into()))?;
    if bytes.len() != INPUT_SAMPLES * 2 {
        return Err(Error::Protocol);
    }
    send_frame(sink, WireMessage::Binary(bytes.into())).await
}

async fn send_frame<S>(sink: &mut S, frame: WireMessage) -> Result<()>
where
    S: Sink<WireMessage> + Unpin,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    timeout(Duration::from_secs(60), sink.send(frame))
        .await
        .map_err(|_| Error::Io(io::Error::from(io::ErrorKind::TimedOut)))?
        .map_err(io::Error::other)?;
    Ok(())
}

impl Client {
    /// Opens the authenticated voice WebSocket without sending any command.
    pub async fn voice(&self) -> Result<Voice> {
        let Reply { response, driver } = self.request(Method::GET, PATH, vec![]).await?;
        let driver = Arc::new(driver);
        let upgrade = hyper::upgrade::on(response)
            .await
            .map_err(io::Error::other)?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_FRAME))
            .max_message_size(Some(MAX_FRAME));
        let stream =
            WebSocketStream::from_raw_socket(TokioIo::new(upgrade), Role::Client, Some(config))
                .await;
        Ok(Voice {
            stream,
            driver,
            tools: Arc::from(Vec::<String>::new()),
        })
    }

    /// Opens a realtime session, sends [`Command::Open`] with `options`, and
    /// waits for the server's `Ready` event. The returned [`Voice::tools`]
    /// lists the tools the server actually offers; tools are never dispatched
    /// automatically.
    pub async fn realtime(&self, options: RealtimeOptions) -> Result<Voice> {
        let mut voice = self.voice().await?;
        voice.write_command(&Command::Open { options }).await?;
        loop {
            let event = timeout(Duration::from_secs(120), voice.read_event())
                .await
                .map_err(|_| Error::Io(io::Error::from(io::ErrorKind::TimedOut)))??;
            match event {
                VoiceEvent::Control(Event::Ready { tools }) => {
                    voice.tools = tools.into();
                    return Ok(voice);
                }
                VoiceEvent::Control(Event::Error { message }) => {
                    return Err(Error::Server(message));
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_core::ToolCall;
    use serde_json::json;

    fn activity(id: u64, activity: Activity) -> Event {
        Event::Activity {
            id,
            activity,
            elapsed_ms: 1,
        }
    }

    fn call(request: u64, id: &str) -> Event {
        Event::ToolCall {
            request,
            call: ToolCall::new(id, "local", json!({"key": "s3cret"})),
        }
    }

    fn metrics(id: u64, segment: u64) -> Event {
        Event::SegmentMetrics {
            id,
            segment,
            characters: 1,
            samples: 1,
            queue_ms: 0,
            inference_ms: 0,
        }
    }

    fn finished(id: u64, call_id: &str) -> Event {
        activity(
            id,
            Activity::ToolFinished {
                call_id: call_id.into(),
            },
        )
    }

    fn started(id: u64, call_id: &str) -> Event {
        activity(
            id,
            Activity::ToolStarted {
                call_id: call_id.into(),
            },
        )
    }

    #[test]
    fn activity_overlaps_and_done_ignores_late_events() {
        let mut t = Tracker::default();
        t.observe(&Event::SpeechStarted);
        t.observe(&Event::Transcribing);
        assert!(!t.state.speech && t.state.transcribing);
        t.observe(&Event::Transcript {
            text: "secret".into(),
        });
        assert!(!t.state.transcribing);
        t.observe(&Event::ResponseStarted { id: 1 });
        t.observe(&activity(1, Activity::SynthesisStarted { segment: 1 }));
        t.observe(&activity(1, Activity::SynthesisStarted { segment: 2 }));
        t.observe_audio(1);
        assert!(t.state.is_generating() && t.state.is_synthesizing() && t.state.is_transmitting());
        t.observe(&activity(1, Activity::GenerationFinished));
        assert!(t.state.generating.is_empty() && t.state.is_synthesizing());
        t.observe(&metrics(1, 1));
        assert!(t.state.is_synthesizing() && t.state.is_transmitting());
        t.observe(&activity(1, Activity::SynthesisFinished { segment: 2 }));
        assert!(t.state.synthesizing.is_empty() && t.state.is_transmitting());
        t.observe(&Event::SegmentEnd { id: 1, segment: 1 });
        t.observe(&Event::Done { id: 1 });
        assert!(t.state.is_idle());
        t.observe_audio(1);
        t.observe(&activity(1, Activity::SynthesisStarted { segment: 2 }));
        t.observe(&activity(1, Activity::FirstAudioSent));
        t.observe(&Event::SegmentEnd { id: 1, segment: 2 });
        t.observe(&Event::Interrupted { id: 1 });
        assert!(t.state.is_idle());
    }

    #[test]
    fn interruption_clears_only_matching_response_and_ignores_late_events() {
        let mut t = Tracker::default();
        t.observe(&Event::ResponseStarted { id: 1 });
        t.observe(&activity(1, Activity::SynthesisStarted { segment: 1 }));
        t.observe(&activity(1, Activity::FirstAudioSent));
        t.observe_audio(1);
        t.observe(&call(7, "call-1"));
        t.observe(&started(1, "web-1"));
        t.observe(&Event::SpeechStarted);
        t.observe(&Event::Interrupted { id: 1 });
        assert!(t.state.generating.is_empty() && t.state.synthesizing.is_empty());
        assert!(t.state.transmitting.is_empty() && t.state.speech);
        assert!(t.state.pending_tools.is_empty() && t.state.server_tools.is_empty());

        t.observe_audio(1);
        t.observe(&activity(1, Activity::SynthesisStarted { segment: 2 }));
        t.observe(&Event::SegmentEnd { id: 1, segment: 2 });
        t.observe(&metrics(1, 2));
        t.observe(&Event::Done { id: 1 });
        t.observe(&Event::ResponseStarted { id: 1 });
        assert!(t.state.generating.is_empty() && t.state.synthesizing.is_empty());
        assert!(t.state.transmitting.is_empty());
        assert!(t.state.speech);
        t.observe(&Event::Transcribing);
        t.observe(&Event::Transcript {
            text: "Wait".into(),
        });
        t.observe(&Event::ResponseStarted { id: 2 });
        t.observe_audio(2);
        t.observe(&call(9, "call-2"));
        t.observe(&Event::Interrupted { id: 1 });
        t.observe(&Event::Done { id: 1 });
        assert_eq!(t.state.generating, BTreeSet::from([2]));
        assert_eq!(t.state.transmitting, BTreeSet::from([2]));
        assert_eq!(t.state.pending_tools, BTreeSet::from([9]));
        t.observe(&Event::Done { id: 2 });
        assert!(t.state.is_idle());
    }

    #[test]
    fn tool_cancellation_and_finished_clear_matching_pending() {
        let mut t = Tracker::default();
        t.observe(&call(4, "call-a"));
        t.observe(&call(5, "call-b"));
        t.observe(&Event::ToolCancel { request: 4 });
        t.observe(&Event::ToolCancel { request: 4 });
        t.observe(&call(4, "call-a"));
        assert_eq!(t.state.pending_tools, BTreeSet::from([5]));
        t.observe(&Event::ToolCancel { request: 6 });
        t.observe(&call(6, "call-c"));
        assert_eq!(t.state.pending_tools, BTreeSet::from([5]));
        t.observe(&Event::ToolCancel { request: 5 });
        assert!(t.state.pending_tools.is_empty());
        t.observe(&Event::ResponseStarted { id: 1 });
        t.observe(&call(8, "call-1"));
        t.observe(&finished(1, "other"));
        assert_eq!(t.state.pending_tools, BTreeSet::from([8]));
        t.observe(&finished(1, "call-1"));
        assert!(t.state.pending_tools.is_empty());
        t.observe(&call(8, "call-1"));
        assert!(t.state.pending_tools.is_empty());
    }

    #[test]
    fn server_tools_are_separate_and_response_end_clears_pending() {
        let mut t = Tracker::default();
        t.observe(&Event::ResponseStarted { id: 1 });
        t.observe(&started(1, "web-1"));
        t.observe(&call(4, "client-1"));
        assert_eq!(t.state.server_tools, BTreeSet::from(["web-1".to_owned()]));
        assert_eq!(t.state.pending_tools, BTreeSet::from([4]));
        assert!(t.state.has_server_tools() && t.state.has_pending_tools());
        t.observe(&finished(1, "web-1"));
        assert!(t.state.server_tools.is_empty());
        assert_eq!(t.state.pending_tools, BTreeSet::from([4]));

        t.observe(&started(1, "web-2"));
        t.observe(&Event::Done { id: 1 });
        assert!(t.state.is_idle());
        // Monotone high-water marks reject stale response and request ids.
        t.observe(&Event::ResponseStarted { id: 1 });
        t.observe(&call(4, "client-1"));
        assert!(t.state.is_idle());
        t.observe(&Event::ResponseStarted { id: 2 });
        assert_eq!(t.state.generating, BTreeSet::from([2]));
    }

    #[test]
    fn speech_and_transcription_overlap_without_losing_new_speech() {
        let mut t = Tracker::default();
        t.observe(&Event::SpeechStarted);
        t.observe(&Event::Transcribing);
        t.observe(&Event::SpeechStarted);
        assert!(t.state.speech && t.state.transcribing);
        t.observe(&Event::Transcript { text: "old".into() });
        assert!(t.state.speech && !t.state.transcribing);
        t.observe(&Event::Transcribing);
        assert!(!t.state.speech && t.state.transcribing);
        t.observe(&Event::InputMetrics {
            turn: None,
            speech_ms: 100,
            endpoint_ms: 20,
            queue_ms: 1,
            inference_ms: 30,
        });
        assert!(!t.state.transcribing);
        t.observe(&Event::SpeechStarted);
        t.observe(&Event::Transcript {
            text: "legacy".into(),
        });
        assert!(!t.state.speech && !t.state.transcribing);
    }

    #[test]
    fn state_contains_no_transcript_audio_arguments_or_secrets() {
        let mut t = Tracker::default();
        t.observe(&Event::SpeechStarted);
        t.observe(&Event::Transcript {
            text: "s3cret transcript".into(),
        });
        t.observe(&Event::ResponseStarted { id: 3 });
        t.observe(&Event::Text {
            id: 3,
            text: "s3cret text".into(),
        });
        t.observe(&call(9, "call-1"));
        t.observe(&Event::Error {
            message: "s3cret error".into(),
        });
        t.observe_audio(3);
        t.observe(&Event::Done { id: 3 });

        let debug = format!("{:?}", t.state);
        assert!(!debug.contains("s3cret") && !debug.contains("transcript"));
        assert!(!debug.contains("call-1") && !debug.contains("key"));
        assert!(t.state.is_idle());
    }
}

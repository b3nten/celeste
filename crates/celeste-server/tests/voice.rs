#![cfg(all(feature = "voice", unix))]

use std::{path::Path, sync::Arc, time::Duration};

use celeste_client::{Client, VoiceEvent, VoiceReceiver, VoiceSender};
use celeste_core::{CompletionRequest, Role, Script, ScriptedModel};
use celeste_protocol::voice::{Command, Event, INPUT_SAMPLES};
use celeste_server::{Config, Server, config::TitleModel};
use tokio::{sync::mpsc, time::timeout};

const RATE: usize = 16_000;
const SILENCE_MS: usize = 800;
const FIRST_ANSWER: &str = "The first part is already complete. This part has not played yet.";
const SECOND_ANSWER: &str = "Both sentences were played completely. Nothing remains unplayed.";
const THIRD_ANSWER: &str = "The stale acknowledgement should be ignored. This sentence must stay unconfirmed while the response is still being transmitted.";

#[derive(Default)]
struct Turn {
    id: u64,
    transcript: String,
    answer: String,
    audio: Vec<f32>,
    segments: Vec<(u64, usize)>,
    pending_audio: usize,
    done: bool,
}

impl Turn {
    fn tracked_event(&mut self, event: VoiceEvent) {
        match event {
            VoiceEvent::Control(Event::Activity { .. }) => {}
            VoiceEvent::Control(
                Event::VerbatimStarted { .. }
                | Event::Transcribing
                | Event::InputMetrics { .. }
                | Event::SegmentMetrics { .. }
                | Event::ToolCall { .. }
                | Event::ToolCancel { .. },
            ) => panic!("unexpected extended realtime event on legacy socket"),
            VoiceEvent::Control(Event::SpeechStarted) => {}
            VoiceEvent::Control(Event::Transcript { text }) => self.transcript = text,
            VoiceEvent::Control(Event::ResponseStarted { id }) => {
                assert_eq!(self.id, 0, "duplicate ResponseStarted");
                self.id = id;
            }
            VoiceEvent::Control(Event::Text { id, text }) => {
                assert_eq!(self.id, id, "Text for the wrong response");
                self.answer.push_str(&text);
            }
            VoiceEvent::Control(Event::SegmentEnd { id, segment }) => {
                assert_eq!(self.id, id, "SegmentEnd for the wrong response");
                assert_eq!(
                    segment,
                    self.segments.len() as u64 + 1,
                    "segments must be 1-based and sequential"
                );
                assert!(
                    self.pending_audio > 0,
                    "segment {segment} ended without audio"
                );
                self.segments.push((segment, self.pending_audio));
                self.pending_audio = 0;
            }
            VoiceEvent::Control(Event::Done { id }) => {
                assert_eq!(self.id, id, "Done for the wrong response");
                assert_eq!(self.pending_audio, 0, "audio sent after the last segment");
                self.done = true;
            }
            VoiceEvent::Control(Event::Interrupted { id }) => {
                panic!("unexpected interruption of response {id}")
            }
            VoiceEvent::Control(Event::Error { message }) => panic!("voice error: {message}"),
            VoiceEvent::Control(Event::Ready { .. }) => panic!("unexpected Ready event"),
            VoiceEvent::Control(Event::Tool { id, name }) => {
                panic!("unexpected tool {name} for response {id}")
            }
            VoiceEvent::Audio { id, samples } => {
                assert_eq!(self.id, id, "audio for the wrong response");
                self.pending_audio += samples.len();
                self.audio.extend_from_slice(&samples);
            }
        }
    }
}

enum Action {
    Audio(Vec<f32>),
    Command(Command),
}

struct TrackedClient {
    actions: mpsc::UnboundedSender<Action>,
    receiver: VoiceReceiver,
}

impl TrackedClient {
    fn new(mut sender: VoiceSender, receiver: VoiceReceiver) -> Self {
        let (actions, mut inbox) = mpsc::unbounded_channel::<Action>();
        tokio::spawn(async move {
            while let Some(action) = inbox.recv().await {
                match action {
                    Action::Audio(samples) => {
                        for frame in samples.as_chunks::<INPUT_SAMPLES>().0 {
                            if sender.audio(frame).await.is_err() {
                                return;
                            }
                            tokio::task::yield_now().await;
                        }
                    }
                    Action::Command(command) => {
                        if sender.send(&command).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self { actions, receiver }
    }

    fn audio(&self, input: &[f32]) {
        self.actions
            .send(Action::Audio(input.to_vec()))
            .expect("voice sender stopped");
    }

    fn played(&self, id: u64, segment: u64) {
        self.actions
            .send(Action::Command(Command::Played { id, segment }))
            .expect("voice sender stopped");
    }

    async fn next(&mut self) -> VoiceEvent {
        timeout(Duration::from_secs(120), self.receiver.next())
            .await
            .expect("timed out waiting for a voice event")
            .expect("voice receive failed")
    }

    async fn turn(&mut self) -> Turn {
        let mut turn = Turn::default();
        while !turn.done {
            let event = self.next().await;
            turn.tracked_event(event);
        }
        turn
    }

    async fn interrupted_turn(&mut self, old: &mut Turn) -> Turn {
        let old_id = old.id;
        let mut interrupted = false;
        loop {
            match self.next().await {
                VoiceEvent::Control(Event::Interrupted { id }) => {
                    assert_eq!(id, old_id, "interrupted the wrong response");
                    assert!(!interrupted, "duplicate Interrupted");
                    interrupted = true;
                }
                VoiceEvent::Control(Event::SpeechStarted) => {
                    assert!(interrupted, "expected Interrupted before SpeechStarted");
                    break;
                }
                event => old.tracked_event(event),
            }
        }
        self.turn().await
    }
}

#[tokio::test]
#[ignore = "needs the local speech packs in target/voice-models"]
async fn voice_turn_transcribes_answers_plays_audio_and_keeps_history() {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let models = workspace.join("target/voice-models");
    assert!(
        models.is_dir(),
        "missing {}; run sh crates/celeste-voice/models.sh from the workspace root",
        models.display()
    );
    let models = std::fs::canonicalize(&models).expect("canonicalize voice-models");
    let mut input =
        load_wav(&models.join("sherpa-onnx-streaming-zipformer-en-2023-06-26/test_wavs/0.wav"));
    let remainder = input.len() % INPUT_SAMPLES;
    if remainder != 0 {
        let len = input.len();
        input.resize(len + INPUT_SAMPLES - remainder, 0.0);
    }
    let len = input.len();
    input.resize(len + RATE * SILENCE_MS / 1000, 0.0);

    let dir = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(&models, dir.path().join("voice-models"))
        .expect("symlink voice-models into the temporary config dir");
    Config {
        title_model: TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();

    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("Hello there"),
        Script::says("Hello again"),
        Script::says("A fresh conversation."),
        Script::says(FIRST_ANSWER),
        Script::says(SECOND_ANSWER),
        Script::says(THIRD_ANSWER),
        Script::says("Understood."),
        Script::says("**API**: 12ms."),
    ]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());

    timeout(Duration::from_secs(180), async {
        let original = client.workspaces().await.unwrap();
        let voice = client.voice().await.expect("open voice websocket");
        let (mut sender, mut receiver) = voice.split();
        sender
            .send(&Command::Start { web: false })
            .await
            .expect("send start");
        match timeout(Duration::from_secs(120), receiver.next())
            .await
            .expect("timed out waiting for Ready")
            .expect("receive failed")
        {
            VoiceEvent::Control(Event::Ready { tools }) => {
                assert!(tools.is_empty(), "web:false offered tools: {tools:?}");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        let (returned, first) = run_turn(sender, &mut receiver, &input).await;
        sender = returned;
        assert!(
            first.transcript.to_lowercase().contains("yellow lamps"),
            "real transcription missing: {:?}",
            first.transcript
        );
        assert!(
            first.answer.contains("Hello there"),
            "scripted answer missing: {:?}",
            first.answer
        );
        assert_audio(&first);

        let (returned, second) = run_turn(sender, &mut receiver, &input).await;
        sender = returned;
        assert!(
            second.transcript.to_lowercase().contains("yellow lamps"),
            "real transcription missing on the second turn: {:?}",
            second.transcript
        );
        assert!(
            second.answer.contains("Hello again"),
            "scripted answer missing on the second turn: {:?}",
            second.answer
        );
        assert_audio(&second);
        assert_ne!(first.id, second.id, "each response needs its own id");
        drop(sender);

        let requests = model.requests();
        assert_eq!(requests.len(), 2, "expected one model request per turn");
        let first_history = requests[0]
            .messages
            .iter()
            .map(|message| message.text())
            .collect::<Vec<_>>()
            .join("\n")
            .to_lowercase();
        assert!(
            first_history.contains("yellow lamps"),
            "first request did not contain the transcription: {first_history:?}"
        );
        let history = requests[1]
            .messages
            .iter()
            .map(|message| message.text())
            .collect::<Vec<_>>();
        assert_eq!(
            history
                .iter()
                .filter(|text| text.to_lowercase().contains("yellow lamps"))
                .count(),
            2,
            "second request should carry both user transcripts: {history:?}"
        );
        assert!(
            history.iter().any(|text| text.contains("Hello there")),
            "second request should carry the first answer: {history:?}"
        );
        drop(receiver);
        // Reuse warmed speech inference, never the previous socket's agent or tools.
        let (mut sender, mut receiver) = client.voice().await.unwrap().split();
        sender.send(&Command::Start { web: true }).await.unwrap();
        let VoiceEvent::Control(Event::Ready { tools }) = receiver.next().await.unwrap() else {
            panic!("new socket must advertise its own tools");
        };
        assert_eq!(tools, ["web_fetch"]);
        let (_, fresh) = run_turn(sender, &mut receiver, &input).await;
        assert_audio(&fresh);
        let requests = model.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].messages.len(), 1);
        assert_eq!(requests[2].tools.len(), 1);
        assert_eq!(requests[2].tools[0].name, "web_fetch");
        drop(receiver);

        // Playback-aware tracked mode: post-Done interruption, fully
        // acknowledged completion, stale acknowledgements and an interruption
        // during active audio transmission.
        let (mut sender, receiver) = client.voice().await.unwrap().split();
        sender
            .send(&Command::StartTracked { web: false })
            .await
            .unwrap();
        let mut tracked = TrackedClient::new(sender, receiver);
        match tracked.next().await {
            VoiceEvent::Control(Event::Ready { tools }) => {
                assert!(tools.is_empty(), "web:false offered tools: {tools:?}");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        tracked.audio(&input);
        let mut first = tracked.turn().await;
        assert_eq!(first.answer, FIRST_ANSWER);
        assert_eq!(first.segments.len(), 2, "expected two spoken segments");
        assert_eq!(
            first
                .segments
                .iter()
                .map(|(segment, _)| *segment)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(first.segments.iter().all(|(_, samples)| *samples > 0));
        assert_audio(&first);
        // Simulated playback heard only the first phrase before the user spoke.
        tracked.played(first.id, 1);

        tracked.audio(&input);
        let second = tracked.interrupted_turn(&mut first).await;
        assert_eq!(second.answer, SECOND_ANSWER);
        assert_eq!(second.segments.len(), 2);
        assert_audio(&second);
        let requests = model.requests();
        assert_eq!(requests.len(), 5);
        assert_interrupted(
            &requests[4],
            "The first part is already complete",
            "This part has not played yet",
        );

        // Fully acknowledging every segment after Done prevents interruption.
        tracked.played(second.id, 1);
        tracked.played(second.id, 2);
        tracked.audio(&input);
        let mut third = Turn::default();
        while third.segments.is_empty() {
            let event = tracked.next().await;
            third.tracked_event(event);
            assert!(!third.done, "response ended before its first segment");
        }
        assert_eq!(third.answer, THIRD_ANSWER);
        assert_eq!(third.segments.len(), 1);
        assert_audio(&third);
        let requests = model.requests();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            last_user_message(&requests[5]),
            third.transcript,
            "fully acknowledged playback must not add interruption metadata"
        );
        assert_eq!(metadata_count(&requests[5]), 1);
        assert!(
            requests[5]
                .messages
                .iter()
                .any(|message| message.role == Role::Assistant && message.text() == SECOND_ANSWER),
            "fully acknowledged answer should remain intact"
        );

        // Acknowledge only the first phrase, then interrupt while the second
        // phrase is still transmitting. The stale ack for the old ID must not
        // count as acknowledgement of the current response.
        tracked.played(third.id, 1);
        tracked.played(first.id, 2);
        tracked.played(second.id, 2);
        tracked.audio(&input);
        let fourth = tracked.interrupted_turn(&mut third).await;
        assert!(
            !third.done,
            "expected interruption during active transmission"
        );
        assert_eq!(fourth.answer, "Understood.");
        assert_audio(&fourth);
        let requests = model.requests();
        assert_eq!(requests.len(), 7);
        assert_eq!(metadata_count(&requests[6]), 2);
        assert_interrupted(
            &requests[6],
            "The stale acknowledgement should be ignored",
            "This sentence must stay unconfirmed",
        );
        tracked.played(fourth.id, 1);

        // Also exercise the extended wire format with real speech, no hardware.
        let voice = client
            .realtime(celeste_protocol::voice::RealtimeOptions {
                audio_input: true,
                audio_output: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let (mut sender, mut receiver) = voice.split();
        for frame in input.as_chunks::<INPUT_SAMPLES>().0 {
            sender.audio(frame).await.unwrap();
        }
        let mut began = false;
        let mut endpoint = false;
        let mut samples = 0;
        let mut rendered = 0;
        let mut display = String::new();
        loop {
            match receiver.next().await.unwrap() {
                VoiceEvent::Control(Event::Transcribing) => {
                    began = true;
                    assert!(receiver.state().transcribing);
                }
                VoiceEvent::Control(Event::InputMetrics {
                    speech_ms, turn, ..
                }) => {
                    let turn = turn.expect("missing Smart Turn diagnostics");
                    eprintln!("server endpoint: {turn:?}");
                    assert!(
                        turn.probability
                            .is_some_and(|score| score >= celeste_voice::turn::THRESHOLD)
                    );
                    assert!(!turn.timed_out && !turn.limit);
                    assert!(began && speech_ms > 0);
                    endpoint = true;
                }
                VoiceEvent::Control(Event::SegmentMetrics {
                    samples: n,
                    characters,
                    ..
                }) => {
                    assert!(endpoint && n > 0);
                    assert_eq!(characters, "A P I: 12 milliseconds.".chars().count() as u64);
                    samples += n;
                }
                VoiceEvent::Control(Event::Text { text, .. }) => display.push_str(&text),
                VoiceEvent::Audio { samples: pcm, .. } => rendered += pcm.len() as u64,
                VoiceEvent::Control(Event::Done { .. }) => break,
                VoiceEvent::Control(Event::Error { message }) => panic!("{message}"),
                _ => (),
            }
        }
        assert!(samples > 0);
        assert_eq!(display, "**API**: 12ms.");
        assert_eq!(rendered, samples);
        assert!(receiver.state().is_idle());
        // Application speech waits for playback, bypasses the agent and uses the same output pipeline.
        let before = model.requests().len();
        sender.speak("Build complete.").await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), receiver.next())
                .await
                .is_err()
        );
        sender
            .send(&Command::Played { id: 1, segment: 1 })
            .await
            .unwrap();
        assert!(matches!(
            receiver.next().await.unwrap(),
            VoiceEvent::Control(Event::VerbatimStarted { id: 2 })
        ));
        let mut direct = 0;
        loop {
            let event = receiver.next().await.unwrap();
            assert!(!receiver.state().is_generating());
            match event {
                VoiceEvent::Control(Event::Text { id: 2, text }) => {
                    assert_eq!(text, "Build complete.")
                }
                VoiceEvent::Audio { id: 2, samples } => direct += samples.len(),
                VoiceEvent::Control(Event::Done { id: 2 }) => break,
                VoiceEvent::Control(Event::Error { message }) => panic!("{message}"),
                _ => (),
            }
        }
        assert!(direct > 0);
        assert_eq!(model.requests().len(), before);
        assert_eq!(client.workspaces().await.unwrap(), original);
        for workspace in original {
            assert!(client.sessions(workspace.id).await.unwrap().is_empty());
        }
    })
    .await
    .unwrap();
    server.abort();
}

async fn run_turn(
    sender: VoiceSender,
    receiver: &mut VoiceReceiver,
    input: &[f32],
) -> (VoiceSender, Turn) {
    let audio = input.to_vec();
    let send = tokio::spawn(async move {
        let mut sender = sender;
        for frame in audio.as_chunks::<INPUT_SAMPLES>().0 {
            sender.audio(frame).await.expect("send audio frame");
            tokio::task::yield_now().await;
        }
        sender
    });
    let turn = receive_turn(receiver).await;
    let sender = send.await.expect("audio sender task panicked");
    (sender, turn)
}

async fn receive_turn(receiver: &mut VoiceReceiver) -> Turn {
    let mut transcript = String::new();
    let mut response = None;
    let mut answer = String::new();
    let mut audio = Vec::new();
    loop {
        let event = timeout(Duration::from_secs(120), receiver.next())
            .await
            .expect("timed out waiting for a voice event")
            .expect("voice receive failed");
        match event {
            VoiceEvent::Control(
                Event::VerbatimStarted { .. }
                | Event::Transcribing
                | Event::InputMetrics { .. }
                | Event::SegmentMetrics { .. }
                | Event::ToolCall { .. }
                | Event::ToolCancel { .. },
            ) => panic!("unexpected extended realtime event on legacy socket"),
            VoiceEvent::Control(Event::SpeechStarted) => {}
            VoiceEvent::Control(Event::Transcript { text }) => transcript = text,
            VoiceEvent::Control(Event::ResponseStarted { id }) => {
                assert!(response.is_none(), "duplicate ResponseStarted");
                response = Some(id);
            }
            VoiceEvent::Control(Event::Text { id, text }) => {
                assert_eq!(response, Some(id), "Text for the wrong response");
                answer.push_str(&text);
            }
            VoiceEvent::Control(Event::Done { id }) => {
                assert_eq!(response, Some(id), "Done for the wrong response");
                return Turn {
                    id,
                    transcript,
                    answer,
                    audio,
                    segments: Vec::new(),
                    pending_audio: 0,
                    done: true,
                };
            }
            VoiceEvent::Control(Event::SegmentEnd { .. }) => {
                panic!("legacy Start must not send SegmentEnd")
            }
            VoiceEvent::Control(Event::Activity { .. }) => {
                panic!("legacy Start must not send Activity")
            }
            VoiceEvent::Control(Event::Error { message }) => panic!("voice error: {message}"),
            VoiceEvent::Control(Event::Ready { .. }) => panic!("unexpected Ready event"),
            VoiceEvent::Control(Event::Tool { id, name }) => {
                panic!("unexpected tool {name} for response {id}")
            }
            VoiceEvent::Control(Event::Interrupted { id }) => {
                panic!("unexpected interruption of response {id}")
            }
            VoiceEvent::Audio { id, samples } => {
                assert_eq!(response, Some(id), "audio for the wrong response");
                audio.extend_from_slice(&samples);
            }
        }
    }
}

fn assert_interrupted(request: &CompletionRequest, confirmed: &str, unplayed: &str) {
    let message = request
        .messages
        .iter()
        .rev()
        .find(|message| {
            message.role == Role::User && message.text().contains("Voice playback interrupted")
        })
        .map(|message| message.text())
        .expect("request has no interrupted playback user message");
    assert!(
        message.to_lowercase().contains("yellow lamps"),
        "interrupted message lost the transcript: {message:?}"
    );
    assert!(
        message.contains("Voice playback interrupted"),
        "interrupted message missing metadata: {message:?}"
    );
    assert!(
        message.contains(confirmed),
        "interrupted message missing confirmed prefix: {message:?}"
    );
    assert!(
        !message.contains(unplayed),
        "interrupted message included unplayed speech: {message:?}"
    );
}

fn last_user_message(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| message.text())
        .expect("request has no user message")
}

fn metadata_count(request: &CompletionRequest) -> usize {
    request
        .messages
        .iter()
        .filter(|message| {
            message.role == Role::User && message.text().contains("Voice playback interrupted")
        })
        .count()
}

fn assert_audio(turn: &Turn) {
    assert!(
        !turn.audio.is_empty(),
        "response {} produced no audio",
        turn.id
    );
    assert!(
        turn.audio.iter().all(|sample| sample.is_finite()),
        "response {} produced non-finite audio",
        turn.id
    );
    assert!(
        turn.audio.iter().any(|sample| *sample != 0.0),
        "response {} produced only silence",
        turn.id
    );
}

fn load_wav(path: &Path) -> Vec<f32> {
    let bytes =
        std::fs::read(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    assert!(
        bytes.len() >= 12 && bytes[..4] == b"RIFF"[..] && bytes[8..12] == b"WAVE"[..],
        "{} is not a RIFF/WAVE file",
        path.display()
    );
    let mut format = None;
    let mut data = None;
    let mut offset = 12;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let end = start.checked_add(size).expect("WAV chunk size overflow");
        assert!(end <= bytes.len(), "truncated WAV chunk");
        if id == &b"fmt "[..] {
            assert!(size >= 16, "short WAV fmt chunk");
            let tag = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
            let channels = u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]);
            let rate = u32::from_le_bytes(bytes[start + 4..start + 8].try_into().unwrap());
            let bits = u16::from_le_bytes([bytes[start + 14], bytes[start + 15]]);
            format = Some((tag, channels, rate, bits));
        } else if id == &b"data"[..] {
            data = Some(&bytes[start..end]);
        }
        offset = end + (size & 1);
    }
    let (tag, channels, rate, bits) = format.expect("WAV fmt chunk");
    assert_eq!(tag, 1, "expected PCM WAV");
    assert_eq!(channels, 1, "expected mono WAV");
    assert_eq!(rate, RATE as u32, "expected 16 kHz WAV");
    assert_eq!(bits, 16, "expected 16-bit WAV");
    let data = data.expect("WAV data chunk");
    assert!(data.len().is_multiple_of(2), "odd PCM byte count");
    data.as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0)
        .collect()
}

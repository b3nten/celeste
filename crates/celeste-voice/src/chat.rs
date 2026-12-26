use crate::tts::{Selection, Synth};
use crate::{
    audio,
    chunker::Chunker,
    llm::Brain,
    speech::{self, Listener, Transcript},
};
use anyhow::{Context, Result, ensure};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

struct Speaker {
    output: audio::Playback,
    tts: Synth,
    voice: i32,
    speed: f32,
}

impl Speaker {
    fn play(
        &mut self,
        phrases: impl IntoIterator<Item = String>,
        generation: Arc<AtomicU64>,
        id: u64,
        start: Instant,
    ) -> Result<()> {
        let current = || generation.load(Ordering::Acquire) == id;
        if !current() {
            return Ok(());
        }
        let output = &mut self.output;
        let mut first = true;
        for phrase in phrases {
            if !current() {
                return Ok(());
            }
            if !phrase.chars().any(char::is_alphanumeric) {
                continue;
            }
            let audio = self.tts.synthesize(&phrase, self.voice, self.speed)?;
            if !current() {
                return Ok(());
            }
            output.enqueue(id, audio.samples())?;
            if first {
                let deadline = Instant::now() + Duration::from_secs(5);
                while current() && !output.started(id) {
                    ensure!(Instant::now() < deadline, "audio output did not start");
                    thread::sleep(Duration::from_millis(2));
                }
                eprintln!(
                    "First playback callback: {} ms",
                    start.elapsed().as_millis()
                );
                first = false;
            }
        }
        if !current() {
            return Ok(());
        }
        ensure!(!first, "no speakable text returned");
        output.enqueue(id, &vec![0.; self.tts.sample_rate() as usize / 10])?;
        output.finish(id)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        while current() && !output.drained()? {
            ensure!(Instant::now() < deadline, "playback did not finish");
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

pub fn preview(tts: Synth, text: &str, voice: i32, speed: f32) -> Result<()> {
    let start = Instant::now();
    let mut chunks = Chunker::default();
    let phrases = chunks.push(text).into_iter().chain(chunks.finish());
    let generation = Arc::new(AtomicU64::new(1));
    let (output, _stream) = audio::Playback::raw(tts.sample_rate(), generation.clone())?;
    Speaker {
        tts,
        voice,
        speed,
        output,
    }
    .play(phrases, generation, 1, start)
}

// Serialize native synthesis, but never block the microphone or HTTP stream on it.
struct Session {
    brain: Brain,
    speaker: Mutex<Speaker>,
    generation: Arc<AtomicU64>,
}

impl Session {
    async fn respond(
        self: Arc<Self>,
        id: u64,
        history: Vec<(String, String)>,
        user: String,
    ) -> Result<(String, String)> {
        let start = Instant::now();
        let (tx, rx) = mpsc::channel();
        let session = self.clone();
        let playback = tokio::task::spawn_blocking(move || {
            let mut speaker = session
                .speaker
                .lock()
                .map_err(|_| anyhow::anyhow!("speech worker panicked"))?;
            speaker.play(rx, session.generation.clone(), id, start)
        });
        let mut answer = String::new();
        let mut chunks = Chunker::default();
        let result = self
            .brain
            .reply(&history, &user, |delta| {
                if answer.is_empty() && !delta.trim().is_empty() {
                    eprintln!("First text: {} ms", start.elapsed().as_millis());
                }
                answer.push_str(delta);
                for phrase in chunks.push(delta) {
                    let _ = tx.send(phrase);
                }
            })
            .await;
        if result.is_ok() {
            println!("Celeste: {}", answer.trim());
            for phrase in chunks.finish() {
                let _ = tx.send(phrase);
            }
        }
        drop(tx);
        let played = playback.await?;
        result?;
        played?;
        Ok((user, answer))
    }
}

pub fn run(
    root: &Path,
    model: &str,
    silence_ms: u32,
    selection: Selection,
    stt: speech::Stt,
    options: crate::AudioArgs,
) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    let _guard = runtime.enter();
    let brain = Brain::new(model)?;
    let (tts, voice) = selection.load(root)?;
    let speed = selection.speed;
    let mut listener = Listener::new(
        root,
        silence_ms,
        stt,
        false,
        options.vad_threshold,
        options.meter,
    )?;
    let generation = Arc::new(AtomicU64::new(0));
    let (capture, output) =
        audio::duplex(&options.devices(), tts.sample_rate(), generation.clone())?;
    let session = Arc::new(Session {
        brain,
        speaker: Mutex::new(Speaker {
            tts,
            voice,
            speed,
            output,
        }),
        generation,
    });
    let mut history = Vec::new();
    let mut active: Option<tokio::task::JoinHandle<Result<(String, String)>>> = None;
    eprintln!(
        "Final transcripts and conversation history go to Fireworks ({model}); audio stays local."
    );
    capture.run(options.meter, |frame| {
        if active.as_ref().is_some_and(|task| task.is_finished()) {
            match runtime
                .block_on(active.take().unwrap())
                .context("response task failed")?
            {
                Ok(pair) => {
                    history.push(pair);
                    if history.len() > 12 {
                        history.remove(0);
                    }
                }
                Err(e) => eprintln!("Response failed: {e:#}"),
            }
        }
        let event = listener.push(frame)?;
        if (listener.speaking() || matches!(event, Some(Transcript::Final(_))))
            && let Some(task) = active.take()
        {
            session.generation.fetch_add(1, Ordering::AcqRel);
            task.abort();
            eprintln!("Interrupted");
        }
        if let Some(Transcript::Final(user)) = event
            && !user.is_empty()
        {
            println!("You: {user}");
            let id = session.generation.fetch_add(1, Ordering::AcqRel) + 1;
            active = Some(runtime.spawn(session.clone().respond(id, history.clone(), user)));
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })
}

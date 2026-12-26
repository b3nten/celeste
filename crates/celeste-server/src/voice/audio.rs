//! Speech model loading, microphone listening and paced response playback.
use super::Piece;
use crate::sessions::Sessions;
use celeste_protocol::voice::{self, Activity, Event, MAX_AUDIO_SAMPLES, OUTPUT_RATE};
use celeste_voice::{Chunker, Speech};
use std::{io, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{OnceCell, mpsc},
    task::spawn_blocking,
    time::{Instant, sleep_until},
};

fn model_dir(sessions: &Sessions) -> PathBuf {
    let path = sessions.server.config_dir().join("voice-models");
    if path.is_dir() {
        return path;
    }
    // Dev builds use target/{debug,release}/celeste and target/voice-models.
    // Never search the daemon's (potentially untrusted) working directory.
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("debug" | "release")
        )
        && let Some(target) = dir.parent()
        && target.ends_with("target")
        && target.join("voice-models").is_dir()
    {
        return target.join("voice-models");
    }
    path
}

pub(super) async fn load(
    cache: &OnceCell<Arc<Speech>>,
    sessions: &Sessions,
) -> io::Result<Arc<Speech>> {
    cache
        .get_or_try_init(|| async {
            let dir = model_dir(sessions);
            spawn_blocking(move || Speech::load(&dir).map(Arc::new).map_err(io::Error::other))
                .await?
        })
        .await
        .map(Arc::clone)
}

// A dedicated blocking listener keeps native inference off the async executor.
// Closing either channel terminates it, including on server shutdown.
pub(super) async fn listen(
    speech: Arc<Speech>,
    turns: Arc<celeste_voice::turn::SmartTurns>,
    extended: bool,
) -> io::Result<(mpsc::Sender<Vec<f32>>, mpsc::Receiver<io::Result<Event>>)> {
    use celeste_voice::turn::TurnEvent;
    let mut listener =
        spawn_blocking(move || turns.listener(&speech).map_err(io::Error::other)).await??;
    let (input, mut frames) = mpsc::channel::<Vec<f32>>(256);
    let (events, output) = mpsc::channel(8);
    spawn_blocking(move || {
        while let Some(frame) = frames.blocking_recv() {
            if events.is_closed() {
                break;
            }
            let send = |event| {
                let _ = events.blocking_send(Ok(event));
            };
            let result = listener.push(&frame, |event| match event {
                // The first onset still interrupts immediately. A continuation
                // belongs to that same turn, without a second interruption.
                TurnEvent::Started => send(Event::SpeechStarted),
                TurnEvent::Transcribing if extended => send(Event::Transcribing),
                TurnEvent::Final { text, metrics, .. } => {
                    if extended {
                        send(Event::InputMetrics {
                            speech_ms: metrics.speech_ms,
                            endpoint_ms: metrics.endpoint_ms,
                            queue_ms: metrics.queue_ms,
                            inference_ms: metrics.inference_ms,
                            turn: Some(voice::TurnMetrics {
                                probability: metrics.probability,
                                classifier_ms: metrics.classifier_ms,
                                continuations: metrics.continuations,
                                timed_out: metrics.timed_out,
                                limit: metrics.limit,
                            }),
                        });
                    }
                    // Even empty recognition releases the input reservation.
                    send(Event::Transcript { text });
                }
                _ => (),
            });
            if let Err(e) = result {
                let _ = events.blocking_send(Err(io::Error::other(e)));
                break;
            }
        }
    });
    Ok((input, output))
}

#[derive(Clone, Copy)]
struct Clock {
    id: u64,
    start: Instant,
}

impl Clock {
    fn event(self, activity: Activity) -> Event {
        self.event_at(activity, Instant::now())
    }

    fn event_at(self, activity: Activity, at: Instant) -> Event {
        Event::Activity {
            id: self.id,
            activity,
            elapsed_ms: at.duration_since(self.start).as_millis() as u64,
        }
    }
}

const SILENT_TOOL_DELAY: Duration = Duration::from_secs(2);
const ACKNOWLEDGEMENT: &str = "One moment.";

struct Phrase {
    text: String,
    queued: Instant,
    // Dropping the turn's guard invalidates provisional feedback even during TTS.
    feedback: Option<std::sync::Weak<()>>,
}

#[derive(Default)]
struct Feedback {
    deadline: Option<Instant>,
    pending: usize,
    used: bool,
    guard: Option<Arc<()>>,
}

impl Feedback {
    fn stop(&mut self) {
        self.deadline = None;
        self.guard = None;
    }
}

// Dropping this value on barge-in closes both queues, so even uncancellable
// native synthesis cannot deliver stale speech or start another queued phrase.
pub(super) struct ResponseAudio {
    renderer: super::render::Renderer,
    chunker: Chunker,
    bytes: usize,
    phrases: Option<mpsc::Sender<Phrase>>,
    feedback: Feedback,
    audio: mpsc::Receiver<io::Result<Piece>>,
    scheduled: Instant,
}

impl ResponseAudio {
    pub(super) fn new(
        id: u64,
        speech: Arc<Speech>,
        tracked: bool,
        extended: bool,
        start: Instant,
    ) -> Self {
        let measured = extended;
        Self::spawn(id, tracked, extended, start, move |text| {
            if measured {
                speech.synthesize_measured(text).map_err(io::Error::other)
            } else {
                speech
                    .synthesize(text)
                    .map(|samples| (samples, 0, 0))
                    .map_err(io::Error::other)
            }
        })
    }

    fn spawn<S>(id: u64, tracked: bool, extended: bool, start: Instant, synthesize: S) -> Self
    where
        S: Fn(&str) -> io::Result<(Vec<f32>, u64, u64)> + Send + 'static,
    {
        let clock = Clock { id, start };
        let (send, mut phrases) = mpsc::channel::<Phrase>(128);
        // Up to ~4 seconds ready locally so the next phrase can be synthesized
        // while playback proceeds. Only 200 ms of lead goes onto the socket.
        let (frames, audio) = mpsc::channel(88);
        spawn_blocking(move || {
            let mut segment = 0u64;
            while let Some(Phrase {
                text: phrase,
                queued,
                feedback,
            }) = phrases.blocking_recv()
            {
                if frames.is_closed() {
                    return;
                }
                let started = Instant::now();
                // Don't publish a segment or reserve its ID until we know the
                // fallback is still wanted. A failed courtesy cue is nonfatal.
                let prepared = if let Some(guard) = &feedback {
                    if guard.strong_count() == 0 {
                        continue;
                    }
                    let Ok(result) = synthesize(&phrase) else {
                        continue;
                    };
                    if guard.strong_count() == 0 || result.0.is_empty() {
                        continue;
                    }
                    Some(result)
                } else {
                    None
                };
                segment += 1;
                if tracked {
                    if segment == 1 {
                        let event = clock.event_at(Activity::FirstPhraseQueued, queued);
                        if frames.blocking_send(Ok(Piece::Milestone(event))).is_err() {
                            return;
                        }
                    }
                    let event = clock.event_at(Activity::SynthesisStarted { segment }, started);
                    if frames.blocking_send(Ok(Piece::Milestone(event))).is_err() {
                        return;
                    }
                }
                let queued_ms = started.saturating_duration_since(queued).as_millis() as u64;
                let (samples, lock_wait_ms, inference_ms) =
                    match prepared.map_or_else(|| synthesize(&phrase), Ok) {
                        Ok(result) => result,
                        Err(e) => {
                            let _ = frames.blocking_send(Err(e));
                            return;
                        }
                    };
                if samples.is_empty() {
                    let _ = frames
                        .blocking_send(Err(io::Error::other("synthesis returned empty audio")));
                    return;
                }
                if tracked {
                    let event = clock.event(Activity::SynthesisFinished { segment });
                    if frames.blocking_send(Ok(Piece::Milestone(event))).is_err() {
                        return;
                    }
                }
                if extended {
                    let event = Event::SegmentMetrics {
                        id,
                        segment,
                        characters: phrase.chars().count() as u64,
                        samples: samples.len() as u64,
                        queue_ms: queued_ms.saturating_add(lock_wait_ms),
                        inference_ms,
                    };
                    if frames.blocking_send(Ok(Piece::Milestone(event))).is_err() {
                        return;
                    }
                }
                for chunk in samples.chunks(MAX_AUDIO_SAMPLES) {
                    let data =
                        voice::encode_output(id, chunk).expect("valid generation and chunk length");
                    if frames.blocking_send(Ok(Piece::Pcm(data))).is_err() {
                        return;
                    }
                }
                // The cue needs a playback acknowledgement for ordering but
                // must never become assistant text in a later interruption note.
                let delivered = if feedback.is_some() {
                    String::new()
                } else {
                    phrase
                };
                if tracked && frames.blocking_send(Ok(Piece::Marker(delivered))).is_err() {
                    return;
                }
            }
        });
        Self {
            renderer: Default::default(),
            chunker: Chunker::default(),
            bytes: 0,
            phrases: Some(send),
            feedback: Feedback::default(),
            audio,
            scheduled: start,
        }
    }

    pub(super) fn push(&mut self, text: &str) -> io::Result<()> {
        self.bytes += text.len();
        if self.bytes > 16384 {
            return Err(io::Error::other("spoken response too long"));
        }
        let spoken = self.renderer.push(text);
        let chunks = self.chunker.push(&spoken);
        self.queue(chunks)
    }

    /// Application-provided `speak` text must not pass through model formatting.
    pub(super) fn verbatim(&mut self, text: &str) -> io::Result<()> {
        let chunks = self.chunker.push(text);
        self.queue(chunks)?;
        self.finish()
    }

    fn flush(&mut self) -> io::Result<()> {
        let tail = std::mem::take(&mut self.renderer).finish();
        let mut chunks = self.chunker.push(&tail);
        chunks.extend(std::mem::take(&mut self.chunker).finish());
        self.queue(chunks)
    }

    pub(super) fn tool_started(&mut self) -> io::Result<()> {
        self.flush()?;
        let f = &mut self.feedback;
        f.pending += 1;
        if !f.used && f.deadline.is_none() {
            f.deadline = Some(Instant::now() + SILENT_TOOL_DELAY);
        }
        Ok(())
    }

    pub(super) fn tool_finished(&mut self) {
        let f = &mut self.feedback;
        f.pending = f.pending.saturating_sub(1);
        if f.pending == 0 {
            f.stop();
        }
    }

    fn acknowledge(&mut self) {
        let f = &mut self.feedback;
        f.deadline = None;
        f.used = true;
        let guard = Arc::new(());
        let feedback = Some(Arc::downgrade(&guard));
        f.guard = Some(guard);
        if let Some(sender) = &self.phrases {
            let _ = sender.try_send(Phrase {
                text: ACKNOWLEDGEMENT.into(),
                queued: Instant::now(),
                feedback,
            });
        }
    }

    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.feedback.stop();
        let flushed = self.flush();
        self.phrases.take();
        flushed
    }

    fn queue(&mut self, chunks: Vec<String>) -> io::Result<()> {
        for chunk in chunks {
            if chunk.chars().any(char::is_alphanumeric) {
                self.feedback.used = true;
                self.feedback.stop();
                self.phrases
                    .as_ref()
                    .ok_or_else(|| io::Error::other("speech already finished"))?
                    .try_send(Phrase {
                        text: chunk,
                        queued: Instant::now(),
                        feedback: None,
                    })
                    .map_err(|_| io::Error::other("speech queue unavailable"))?;
            }
        }
        Ok(())
    }

    pub(super) async fn next(&mut self) -> io::Result<Option<Piece>> {
        // Absolute deadline survives cancellation of next() by microphone frames.
        if let Some(deadline) = self.feedback.deadline {
            sleep_until(deadline).await;
            self.acknowledge();
        }
        // Keep the socket at most ~200 ms ahead of playback. Delay before
        // receive, so cancellation by another select branch never loses a frame.
        sleep_until(self.scheduled - Duration::from_millis(200)).await;
        let Some(data) = self.audio.recv().await.transpose()? else {
            return Ok(None);
        };
        if let Piece::Pcm(bytes) = &data {
            let samples = (bytes.len() - 8) / 2;
            self.scheduled = self.scheduled.max(Instant::now())
                + Duration::from_secs_f64(samples as f64 / OUTPUT_RATE as f64);
        }
        Ok(Some(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct Stopped(Arc<AtomicBool>);

    impl Drop for Stopped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn fake_response() -> ResponseAudio {
        ResponseAudio::spawn(1, true, false, Instant::now(), |text| {
            Ok((vec![0.0; text.len()], 0, 0))
        })
    }

    async fn marker(response: &mut ResponseAudio) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(1), async {
            while let Some(piece) = response.next().await.unwrap() {
                if let Piece::Marker(text) = piece {
                    return Some(text);
                }
            }
            None
        })
        .await
        .expect("timed out waiting for segment")
    }

    #[tokio::test]
    async fn quick_tools_and_model_acknowledgements_suppress_feedback() {
        for opener in ["", "Let me check."] {
            let mut response = fake_response();
            response.push(opener).unwrap();
            response.tool_started().unwrap();
            assert_eq!(response.feedback.deadline.is_some(), opener.is_empty());
            response.tool_finished();
            assert!(response.feedback.deadline.is_none());
            response.push("The result.").unwrap();
            response.finish().unwrap();
            if !opener.is_empty() {
                assert_eq!(marker(&mut response).await.as_deref(), Some(opener));
            }
            assert_eq!(marker(&mut response).await.as_deref(), Some("The result."));
            assert_eq!(marker(&mut response).await, None);
        }
    }

    #[tokio::test]
    async fn silent_tools_share_one_cue_without_adding_model_text() {
        let mut response = fake_response();
        response.tool_started().unwrap();
        let deadline = response.feedback.deadline.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), response.next())
                .await
                .is_err()
        );
        response.tool_started().unwrap();
        response.tool_finished();
        assert_eq!(response.feedback.deadline, Some(deadline));
        response.feedback.deadline = Some(Instant::now());
        assert_eq!(marker(&mut response).await.as_deref(), Some(""));
        response.tool_finished();
        response.tool_started().unwrap();
        assert!(response.feedback.deadline.is_none());
        response.tool_finished();
        response.push("An answer.").unwrap();
        response.finish().unwrap();
        assert_eq!(marker(&mut response).await.as_deref(), Some("An answer."));
        assert_eq!(marker(&mut response).await, None);
    }

    #[tokio::test]
    async fn late_cue_is_discarded_when_tool_finishes_or_user_interrupts() {
        for interrupt in [false, true] {
            let (started, mut signal) = mpsc::channel(1);
            let (release, wait) = std::sync::mpsc::channel();
            let mut response = ResponseAudio::spawn(1, true, false, Instant::now(), move |text| {
                if text == ACKNOWLEDGEMENT {
                    started.blocking_send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(2)).unwrap();
                }
                Ok((vec![0.; 64], 0, 0))
            });
            response.tool_started().unwrap();
            response.acknowledge();
            signal.recv().await.unwrap();
            if interrupt {
                let guard = Arc::downgrade(response.feedback.guard.as_ref().unwrap());
                drop(response);
                assert!(guard.upgrade().is_none());
                release.send(()).unwrap();
            } else {
                response.tool_finished();
                release.send(()).unwrap();
                response.push("Done.").unwrap();
                response.finish().unwrap();
                assert_eq!(marker(&mut response).await.as_deref(), Some("Done."));
                assert_eq!(marker(&mut response).await, None);
            }
        }
    }

    #[tokio::test]
    async fn slow_consumer_drop_interrupts_saturated_playback() {
        let calls = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let guard = Stopped(stopped.clone());
        let synth_calls = calls.clone();
        let mut response = ResponseAudio::spawn(1, false, false, Instant::now(), move |_| {
            let _ = &guard;
            synth_calls.fetch_add(1, Ordering::Relaxed);
            // Two PCM chunks per phrase; 100 phrases far exceed the 88-piece
            // audio queue.
            Ok((vec![0.0; MAX_AUDIO_SAMPLES * 2], 0, 0))
        });
        for i in 0..100 {
            response
                .phrases
                .as_ref()
                .unwrap()
                .try_send(Phrase {
                    text: format!("phrase {i}"),
                    queued: Instant::now(),
                    feedback: None,
                })
                .unwrap();
        }
        // Slow consumer: take one frame, then stop draining.
        assert!(matches!(
            response.next().await.unwrap(),
            Some(Piece::Pcm(_))
        ));
        let deadline = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::Relaxed) < 45 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let saturated = calls.load(Ordering::Relaxed);
        assert!(
            (45..=46).contains(&saturated),
            "producer did not block on the full audio queue: {saturated}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(calls.load(Ordering::Relaxed), saturated);
        // Dropping the response simulates barge-in while the queue is full.
        drop(response);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !stopped.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("producer stayed blocked after dropping the response");
        assert_eq!(calls.load(Ordering::Relaxed), saturated);
    }

    #[tokio::test]
    async fn spoken_markers_follow_rendering_but_direct_speech_bypasses_it() {
        for direct in [false, true] {
            let expected = if direct {
                "**API**: 12ms"
            } else {
                "A P I: 12 milliseconds"
            };
            let mut response =
                ResponseAudio::spawn(1, true, false, Instant::now(), move |phrase| {
                    assert_eq!(phrase, expected);
                    Ok((vec![0.; 64], 0, 0))
                });
            if direct {
                response.verbatim("**API**: 12ms").unwrap();
            } else {
                response.push("**AP").unwrap();
                response.push("I**: 12ms").unwrap();
                response.finish().unwrap();
            }
            let mut markers = Vec::new();
            while let Some(piece) = response.next().await.unwrap() {
                if let Piece::Marker(text) = piece {
                    markers.push(text);
                }
            }
            assert_eq!(markers, [expected]);
        }
    }

    #[tokio::test]
    async fn extended_reports_milestones_and_segment_metrics() {
        let mut response = ResponseAudio::spawn(7, true, true, Instant::now(), |_| {
            Ok((vec![0.0; 64], 5, 11))
        });
        response.push("Hello there").unwrap();
        response.finish().unwrap();
        let mut milestones = Vec::new();
        let mut pcm = None;
        let mut marker = None;
        loop {
            let piece = tokio::time::timeout(Duration::from_secs(5), response.next())
                .await
                .expect("piece timed out")
                .unwrap();
            match piece {
                Some(Piece::Milestone(event)) => milestones.push(event),
                Some(Piece::Pcm(bytes)) => pcm = Some(bytes),
                Some(Piece::Marker(phrase)) => marker = Some(phrase),
                None => break,
            }
        }
        assert_eq!(marker.as_deref(), Some("Hello there"));
        assert_eq!(pcm.unwrap().len(), 8 + 64 * 2);
        assert!(matches!(
            &milestones[0],
            Event::Activity {
                id: 7,
                activity: Activity::FirstPhraseQueued,
                ..
            }
        ));
        assert!(matches!(
            &milestones[1],
            Event::Activity {
                id: 7,
                activity: Activity::SynthesisStarted { segment: 1 },
                ..
            }
        ));
        assert!(matches!(
            &milestones[2],
            Event::Activity {
                id: 7,
                activity: Activity::SynthesisFinished { segment: 1 },
                ..
            }
        ));
        match &milestones[3] {
            Event::SegmentMetrics {
                id,
                segment,
                characters,
                samples,
                queue_ms,
                inference_ms,
            } => {
                assert_eq!(
                    (*id, *segment, *characters, *samples, *inference_ms),
                    (7, 1, 11, 64, 11)
                );
                assert!(
                    *queue_ms >= 5,
                    "queue_ms did not include lock wait: {queue_ms}"
                );
            }
            other => panic!("expected SegmentMetrics, got {other:?}"),
        }
        assert_eq!(milestones.len(), 4);
    }
}

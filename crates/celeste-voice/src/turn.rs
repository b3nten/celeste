//! Smart Turn v3.2 endpointing. No transcript or language rules enter the
//! classifier. Only the final, accepted utterance goes to Parakeet.
use crate::speech::{self, WINDOW};
use anyhow::{Result, ensure};
use ort::{session::Session, value::Tensor};
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use sherpa_onnx::{OfflineRecognizer, VoiceActivityDetector};
use std::{
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// Production defaults; the diagnostic can override each independently.
pub const SILENCE_MS: u32 = 300;
pub const THRESHOLD: f32 = 0.70;
pub const TIMEOUT_MS: u32 = 2000;
const RATE: usize = 16_000;
const HISTORY: usize = 8 * RATE;
const MAX_TURN: usize = 30 * RATE;
const FFT: usize = 400;
const HOP: usize = 160;
const FRAMES: usize = HISTORY / HOP;
const BANDS: usize = 80;
const MODEL: &str = "smart-turn-v3.2-cpu.onnx";

/// One reusable CPU session. Supply mono 16 kHz samples ending at the last
/// speech boundary, not the silence frame which triggered detection.
pub struct SmartTurn {
    session: Session,
    features: Features,
}

impl SmartTurn {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(MODEL);
        ensure!(
            path.is_file(),
            "missing {}; run sh crates/celeste-voice/models.sh --smart-turn {}",
            path.display(),
            root.display()
        );
        let env = ort::init().build()?;
        let session = Session::builder(&env)?
            .with_intra_threads(4)
            .map_err(|err| anyhow::anyhow!("configuring Smart Turn: {err}"))?
            .commit_from_file(path)?;
        Ok(Self {
            session,
            features: Features::new(),
        })
    }

    /// Probability that the speaker has finished. Only the last eight seconds
    /// are used. The input is left-padded with silence for shorter utterances.
    pub fn predict(&mut self, samples: &[f32]) -> Result<f32> {
        ensure!(!samples.is_empty(), "Smart Turn requires speech samples");
        let values = self.features.extract(samples);
        let input = Tensor::from_array(([1usize, BANDS, FRAMES], values))?;
        let outputs = self.session.run(ort::inputs![input])?;
        let (_, scores) = outputs[0].try_extract_tensor::<f32>()?;
        ensure!(
            scores.len() == 1 && (0.0..=1.0).contains(&scores[0]),
            "invalid Smart Turn score"
        );
        Ok(scores[0])
    }
}

// Whisper Tiny frontend, following pipecat-ai/smart-turn inference.py:
// normalized waveform, centered periodic Hann STFT, Slaney log-mel, 80 dB floor.
struct Features {
    fft: Arc<dyn Fft<f32>>,
    window: [f32; FFT],
    filters: Vec<Vec<(usize, f32)>>,
}
impl Features {
    fn new() -> Self {
        let step = 6.4f64.ln() / 27.;
        let hz = |i: usize| {
            let m = (15. + 8f64.ln() / step) * i as f64 / (BANDS + 1) as f64;
            if m < 15. {
                m * 200. / 3.
            } else {
                1000. * ((m - 15.) * step).exp()
            }
        };
        let filters = (0..BANDS)
            .map(|i| {
                let (a, b, c) = (hz(i), hz(i + 1), hz(i + 2));
                (0..=FFT / 2)
                    .filter_map(|j| {
                        let f = (j * RATE / FFT) as f64;
                        let w = ((f - a) / (b - a)).min((c - f) / (c - b)) * 2. / (c - a);
                        (w > 0.).then_some((j, w as f32))
                    })
                    .collect()
            })
            .collect();
        let window = std::array::from_fn(|i| {
            0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / FFT as f32).cos()
        });
        Self {
            fft: FftPlanner::new().plan_fft_forward(FFT),
            window,
            filters,
        }
    }
    fn extract(&self, input: &[f32]) -> Vec<f32> {
        let mut x = vec![0f32; HISTORY];
        let n = input.len().min(HISTORY);
        x[HISTORY - n..].copy_from_slice(&input[input.len() - n..]);
        let mean = x.iter().map(|&v| v as f64).sum::<f64>() / HISTORY as f64;
        let scale = (x.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / HISTORY as f64
            + 1e-7)
            .sqrt();
        for v in &mut x {
            *v = ((*v as f64 - mean) / scale) as f32;
        }
        let mut scratch = vec![Complex32::default(); self.fft.get_inplace_scratch_len()];
        let mut frame = [Complex32::default(); FFT];
        let mut values = vec![0f32; BANDS * FRAMES];
        let mut peak = f32::NEG_INFINITY;
        for t in 0..FRAMES {
            for (j, sample) in frame.iter_mut().enumerate() {
                let p = (t * HOP + j).abs_diff(FFT / 2);
                let p = if p >= HISTORY { 2 * HISTORY - p - 2 } else { p };
                *sample = Complex32::new(x[p] * self.window[j], 0.);
            }
            self.fft.process_with_scratch(&mut frame, &mut scratch);
            for (i, band) in self.filters.iter().enumerate() {
                let y = band
                    .iter()
                    .map(|&(j, w)| w * frame[j].norm_sqr())
                    .sum::<f32>()
                    .max(1e-10)
                    .log10();
                values[i * FRAMES + t] = y;
                peak = peak.max(y);
            }
        }
        for y in &mut values {
            *y = ((*y).max(peak - 8.) + 4.) / 4.;
        }
        values
    }
}

#[derive(Debug)]
pub enum TurnEvent {
    Started,
    Resumed,
    Prediction {
        probability: f32,
        elapsed: Duration,
        complete: bool,
    },
    Timeout,
    Limit,
    Transcribing,
    Final {
        text: String,
        elapsed: Duration,
        metrics: TurnMetrics,
    },
}

#[derive(Debug, Default)]
pub struct TurnMetrics {
    pub speech_ms: u64,
    pub endpoint_ms: u64,
    pub queue_ms: u64,
    pub inference_ms: u64,
    pub probability: Option<f32>,
    pub classifier_ms: u64,
    pub continuations: u32,
    pub timed_out: bool,
    pub limit: bool,
}

/// A server shares only model weights and sessions, not the audio or turn state.
#[derive(Default)]
pub struct SmartTurns(OnceLock<Option<Arc<Mutex<SmartTurn>>>>);
impl SmartTurns {
    pub fn listener(&self, speech: &speech::Speech) -> Result<SmartListener> {
        let classifier = self
            .0
            .get_or_init(|| match SmartTurn::load(&speech.root) {
                Ok(model) => Some(Arc::new(Mutex::new(model))),
                Err(err) => {
                    eprintln!(
                        "Smart Turn unavailable ({err}); falling back to 400 ms Silero endpointing"
                    );
                    None
                }
            })
            .clone();
        let silence = if classifier.is_some() {
            SILENCE_MS
        } else {
            400
        };
        Ok(SmartListener {
            vad: speech::make_vad(&speech.root, silence, 0.55)?,
            recognizer: speech.parakeet.clone(),
            classifier,
            turn: Turn::new(THRESHOLD, TIMEOUT_MS),
            fed: 0,
            metrics: Default::default(),
            last_end: 0,
            diagnostic: false,
        })
    }
}

/// Holding and timeouts use the audio sample
/// clock, so queued frames during inference are not silently skipped.
pub struct SmartListener {
    vad: VoiceActivityDetector,
    recognizer: Arc<Mutex<OfflineRecognizer>>,
    classifier: Option<Arc<Mutex<SmartTurn>>>,
    metrics: TurnMetrics,
    last_end: u64,
    diagnostic: bool,
    turn: Turn,
    fed: u64,
}

struct Turn {
    samples: Vec<f32>,
    phase: Phase,
    threshold: f32,
    timeout: usize,
}
#[derive(Clone, Copy)]
enum Phase {
    Idle,
    Speaking,
    Waiting { end: usize },
}

impl SmartListener {
    pub fn load(
        root: &Path,
        silence_ms: u32,
        vad_threshold: f32,
        threshold: f32,
        timeout_ms: u32,
    ) -> Result<Self> {
        ensure!(
            (100..=2000).contains(&silence_ms) && timeout_ms > silence_ms && timeout_ms <= 10000,
            "turn timeout must exceed --silence-ms and be at most 10000 ms"
        );
        ensure!(
            (0.0..=1.0).contains(&threshold),
            "--turn-threshold must be between 0 and 1"
        );
        let classifier = SmartTurn::load(root)?;
        Ok(Self {
            vad: speech::make_vad(root, silence_ms, vad_threshold)?,
            recognizer: Arc::new(Mutex::new(speech::parakeet(root)?)),
            classifier: Some(Arc::new(Mutex::new(classifier))),
            metrics: Default::default(),
            last_end: 0,
            diagnostic: true,
            turn: Turn::new(threshold, timeout_ms),
            fed: 0,
        })
    }

    pub fn push(&mut self, frame: &[f32], mut emit: impl FnMut(TurnEvent)) -> Result<()> {
        ensure!(frame.len() == WINDOW, "expected {WINDOW} samples");
        self.vad.accept_waveform(frame);
        self.fed += frame.len() as u64;
        // Silero's front() is timestamped in the input stream. Its segment can
        // include padding; trim only samples after the reported end.
        let trailing = self.vad.front().map(|s| {
            let length = s.n().max(0) as u64;
            self.metrics.speech_ms += length * 1000 / RATE as u64;
            self.last_end = (s.start().max(0) as u64 + length).min(self.fed);
            (self.fed - self.last_end) as usize
        });
        if trailing.is_some() {
            self.vad.pop();
        }
        if trailing.is_some() {
            self.metrics.probability = None;
            self.metrics.classifier_ms = 0;
        }
        let decision = self.turn.push(
            frame,
            self.vad.detected(),
            trailing,
            |x| {
                let Some(classifier) = &self.classifier else {
                    return Ok(None);
                };
                let result = classifier
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Smart Turn lock poisoned"))
                    .and_then(|mut m| m.predict(x));
                match result {
                    Err(err) if !self.diagnostic => {
                        eprintln!(
                            "Smart Turn inference failed ({err}); committing Silero endpoint"
                        );
                        Ok(None)
                    }
                    result => result.map(Some),
                }
            },
            &mut |event| {
                match &event {
                    TurnEvent::Prediction {
                        probability,
                        elapsed,
                        ..
                    } => {
                        self.metrics.probability = Some(*probability);
                        self.metrics.classifier_ms = elapsed.as_millis() as u64;
                    }
                    TurnEvent::Resumed => self.metrics.continuations += 1,
                    TurnEvent::Timeout => self.metrics.timed_out = true,
                    TurnEvent::Limit => self.metrics.limit = true,
                    _ => (),
                }
                emit(event);
            },
        )?;
        if let Some(audio) = decision {
            let mut metrics = std::mem::take(&mut self.metrics);
            if metrics.limit {
                metrics.probability = None;
                metrics.classifier_ms = 0;
            }
            if !metrics.limit {
                metrics.endpoint_ms = self.fed.saturating_sub(self.last_end) * 1000 / RATE as u64;
            }
            self.vad.reset();
            self.fed = 0;
            self.last_end = 0;
            emit(TurnEvent::Transcribing);
            let wait = Instant::now();
            let recognizer = self
                .recognizer
                .lock()
                .map_err(|_| anyhow::anyhow!("Parakeet lock poisoned"))?;
            metrics.queue_ms = wait.elapsed().as_millis() as u64;
            let start = Instant::now();
            let text = speech::transcribe(&recognizer, &audio)?;
            drop(recognizer);
            let elapsed = start.elapsed();
            metrics.inference_ms = elapsed.as_millis() as u64;
            emit(TurnEvent::Final {
                text,
                elapsed,
                metrics,
            });
        }
        Ok(())
    }
}
impl Turn {
    fn new(threshold: f32, timeout_ms: u32) -> Self {
        Self {
            samples: Vec::new(),
            phase: Phase::Idle,
            threshold,
            timeout: timeout_ms as usize * (RATE / 1000),
        }
    }
    fn push(
        &mut self,
        frame: &[f32],
        detected: bool,
        trailing: Option<usize>,
        predict: impl FnOnce(&[f32]) -> Result<Option<f32>>,
        emit: &mut impl FnMut(TurnEvent),
    ) -> Result<Option<Vec<f32>>> {
        if matches!(self.phase, Phase::Idle) && !detected && trailing.is_none() {
            if self.samples.len() >= 8 * WINDOW {
                self.samples.drain(..WINDOW);
            }
            self.samples.extend_from_slice(frame);
            return Ok(None);
        }
        self.samples.extend_from_slice(frame);
        match self.phase {
            Phase::Idle => {
                emit(TurnEvent::Started);
                self.phase = Phase::Speaking;
            }
            Phase::Waiting { .. } if detected && trailing.is_none() => {
                emit(TurnEvent::Resumed);
                self.phase = Phase::Speaking;
            }
            _ => (),
        }
        if self.samples.len() >= MAX_TURN {
            emit(TurnEvent::Limit);
        } else {
            if let Some(tail) = trailing {
                let end = self.samples.len().saturating_sub(tail).max(1);
                let start = Instant::now();
                let Some(probability) = predict(&self.samples[..end])? else {
                    // No classifier: accept Silero's endpoint without inventing a score.
                    return Ok(Some(self.take()));
                };
                let complete = probability >= self.threshold;
                emit(TurnEvent::Prediction {
                    probability,
                    complete,
                    elapsed: start.elapsed(),
                });
                if !complete {
                    self.phase = Phase::Waiting { end };
                } else {
                    return Ok(Some(self.take()));
                }
            }
            let Phase::Waiting { end } = self.phase else {
                return Ok(None);
            };
            if self.samples.len() - end < self.timeout {
                return Ok(None);
            }
            emit(TurnEvent::Timeout);
            // The timeout silence is not useful for recognition.
            self.samples
                .truncate((end + 4 * WINDOW).min(self.samples.len()));
        }
        Ok(Some(self.take()))
    }
    fn take(&mut self) -> Vec<f32> {
        self.phase = Phase::Idle;
        std::mem::take(&mut self.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_keeps_audio_but_trims_endpoint_silence_for_scoring() -> Result<()> {
        let mut turn = Turn::new(0.7, 2000);
        let mut events = vec![];
        let mut emit = |event| events.push(event);
        let no_score = |_: &[f32]| panic!("not an endpoint");
        turn.push(&[0.5; WINDOW], true, None, no_score, &mut emit)?;
        assert!(
            turn.push(
                &[0.; WINDOW],
                false,
                Some(WINDOW),
                |x| {
                    assert_eq!(x, &[0.5; WINDOW]);
                    Ok(Some(0.4))
                },
                &mut emit
            )?
            .is_none()
        );
        for _ in 0..30 {
            assert!(
                turn.push(&[0.; WINDOW], false, None, no_score, &mut emit)?
                    .is_none()
            );
        }
        turn.push(&[0.8; WINDOW], true, None, no_score, &mut emit)?;
        let audio = turn
            .push(
                &[0.; WINDOW],
                false,
                Some(WINDOW),
                |x| {
                    assert_eq!(x[0], 0.5);
                    assert_eq!(x.last(), Some(&0.8));
                    Ok(Some(0.9))
                },
                &mut emit,
            )?
            .unwrap();
        assert_eq!(audio.len(), 34 * WINDOW);
        assert!(matches!(
            events[..],
            [
                TurnEvent::Started,
                TurnEvent::Prediction {
                    complete: false,
                    ..
                },
                TurnEvent::Resumed,
                TurnEvent::Prediction { complete: true, .. }
            ]
        ));
        assert!(turn.samples.is_empty());
        Ok(())
    }

    #[test]
    fn timeout_counts_silence_already_seen_and_fires_once() -> Result<()> {
        let mut turn = Turn::new(0.7, 2000);
        let mut timeouts = 0;
        for i in 0..90 {
            let audio = turn.push(
                &[0.; WINDOW],
                i < 13,
                (i == 13).then_some(13 * WINDOW),
                |_| Ok(Some(0.1)),
                &mut |event| {
                    if matches!(event, TurnEvent::Timeout) {
                        timeouts += 1
                    }
                },
            )?;
            assert_eq!(audio.is_some(), i == 63);
        }
        assert_eq!(timeouts, 1);
        Ok(())
    }

    #[test]
    fn no_classifier_commits_silero_without_a_prediction() -> Result<()> {
        let mut turn = Turn::new(THRESHOLD, TIMEOUT_MS);
        let mut events = Vec::new();
        let result = turn.push(&[0.2; WINDOW], false, Some(0), |_| Ok(None), &mut |e| {
            events.push(e)
        })?;
        assert!(result.is_some());
        assert!(matches!(events.as_slice(), [TurnEvent::Started]));
        Ok(())
    }

    #[test]
    fn frontend_pads_on_left_and_keeps_latest_eight_seconds() {
        let f = Features::new();
        let mut x = vec![0.; HISTORY];
        x[HISTORY - 1] = 0.5;
        let expected = f.extract(&x);
        assert_eq!(expected, f.extract(&[0.5]));
        x.insert(0, 1.);
        assert_eq!(expected, f.extract(&x));
        assert!(expected.iter().all(|v| v.is_finite()));
    }

    #[test]
    #[ignore = "requires models.sh and models.sh --smart-turn"]
    fn model_backed_pause_resume_then_timeout() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/voice-models");
        let wav = sherpa_onnx::Wave::read(
            root.join("sherpa-onnx-streaming-zipformer-en-2023-06-26/test_wavs/0.wav")
                .to_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(wav.sample_rate(), RATE as i32);
        // Force the hold path even if the first half sounds conclusive.
        let mut listener = SmartListener::load(&root, SILENCE_MS, 0.55, 1., TIMEOUT_MS)?;
        let mut input = wav.samples().to_vec();
        let middle = input.len() / 2;
        input.splice(middle..middle, vec![0.; RATE]);
        input.extend(vec![0.; 3 * RATE]);
        let mut events = vec![];
        for frame in input.as_chunks::<WINDOW>().0 {
            listener.push(frame, |event| events.push(event))?;
        }
        eprintln!("{events:?}");
        assert!(events.iter().any(|e| matches!(e, TurnEvent::Resumed)));
        assert!(events.iter().any(|e| matches!(e, TurnEvent::Timeout)));
        let finals: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                TurnEvent::Final { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(finals.len(), 1);
        assert!(finals[0].to_lowercase().contains("yellow lamps"));
        // A second turn must not inherit the first one's audio or timing.
        listener.turn.threshold = THRESHOLD;
        events.clear();
        let mut input = wav.samples().to_vec();
        input.extend(vec![0.; RATE]);
        for frame in input.as_chunks::<WINDOW>().0 {
            listener.push(frame, |event| events.push(event))?;
        }
        eprintln!("{events:?}");
        assert!(
            events
                .iter()
                .any(|e| matches!(e,TurnEvent::Prediction{probability,..} if *probability>0.5))
        );
        assert!(events.iter().any(|e|matches!(e,TurnEvent::Final{text,..} if text.to_lowercase().contains("yellow lamps"))));
        Ok(())
    }
}

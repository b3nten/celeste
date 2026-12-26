use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, ensure};
use sherpa_onnx::{
    OfflineRecognizer, OfflineRecognizerConfig, OnlineRecognizer, OnlineRecognizerConfig,
    OnlineStream, SileroVadModelConfig, VadModelConfig, VoiceActivityDetector,
};

use crate::tts::{Engine, Synth};

pub const WINDOW: usize = 512;
const RATE: i32 = 16_000;
const ZIPFORMER: &str = "sherpa-onnx-streaming-zipformer-en-2023-06-26";

#[allow(dead_code)]
const OUTPUT_RATE: u32 = 44_100;
#[allow(dead_code)]
const OUTPUT_VOICE: i32 = 3;
#[allow(dead_code)]
const OUTPUT_SPEED: f32 = 1.0;
#[allow(dead_code)]
const VAD_SILENCE_MS: u32 = 400;
#[allow(dead_code)]
const VAD_THRESHOLD: f32 = 0.55;
const MAX_SPEECH_SECONDS: f32 = 30.;
const MAX_SPEECH_SAMPLES: usize = 30 * RATE as usize;

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn asset(root: &Path, name: &str) -> Result<String> {
    let path = root.join(name);
    ensure!(
        path.is_file(),
        "missing {}; run sh crates/celeste-voice/models.sh from the workspace root",
        path.display()
    );
    Ok(path
        .to_str()
        .context("model paths must be UTF-8")?
        .to_owned())
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum Stt {
    Parakeet,
    Zipformer,
}

pub(crate) fn transcribe(recognizer: &OfflineRecognizer, samples: &[f32]) -> Result<String> {
    let stream = recognizer.create_stream();
    stream.accept_waveform(RATE, samples);
    recognizer.decode(&stream);
    Ok(stream
        .get_result()
        .context("decoding Parakeet result")?
        .text
        .trim()
        .to_owned())
}

pub(crate) fn parakeet(root: &Path) -> Result<OfflineRecognizer> {
    let dir = root.join("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8");
    let mut config = OfflineRecognizerConfig::default();
    let model = &mut config.model_config;
    model.model_type = Some("nemo_transducer".into());
    model.transducer.encoder = Some(asset(&dir, "encoder.int8.onnx")?);
    model.transducer.decoder = Some(asset(&dir, "decoder.int8.onnx")?);
    model.transducer.joiner = Some(asset(&dir, "joiner.int8.onnx")?);
    model.tokens = Some(asset(&dir, "tokens.txt")?);
    model.num_threads = 4;
    model.provider = Some("cpu".into());
    OfflineRecognizer::create(&config).context("loading Parakeet")
}

pub(crate) fn make_vad(
    root: &Path,
    silence_ms: u32,
    threshold: f32,
) -> Result<VoiceActivityDetector> {
    ensure!(
        (0.01..=0.99).contains(&threshold),
        "--vad-threshold must be between 0.01 and 0.99"
    );
    let config = VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(asset(root, "silero_vad.onnx")?),
            threshold,
            min_silence_duration: silence_ms as f32 / 1000.,
            min_speech_duration: 0.096,
            max_speech_duration: MAX_SPEECH_SECONDS,
            window_size: WINDOW as i32,
        },
        sample_rate: RATE,
        num_threads: 1,
        provider: Some("cpu".into()),
        ..Default::default()
    };
    VoiceActivityDetector::create(&config, 40.).context("loading Silero")
}

/// Fixed local speech inference: shared Parakeet recognition and Supertonic
/// voice 3 synthesis at 44.1 kHz, speed 1.0.
#[allow(dead_code)]
pub struct Speech {
    pub(crate) root: PathBuf,
    pub(crate) parakeet: Arc<Mutex<OfflineRecognizer>>,
    tts: Mutex<Synth>,
}

#[allow(dead_code)]
impl Speech {
    /// Mono output sample rate of [`Speech::synthesize`].
    pub const SAMPLE_RATE: u32 = OUTPUT_RATE;

    /// Load the fixed Parakeet and Supertonic voice 3 models from `root`.
    pub fn load(root: &Path) -> Result<Self> {
        // Validate the VAD asset now so listener() does not fail on a partial pack.
        asset(root, "silero_vad.onnx")?;
        let parakeet = parakeet(root)?;
        let tts = Synth::load_quiet(root, Engine::Supertonic)?;
        tts.validate(OUTPUT_VOICE, OUTPUT_SPEED)?;
        ensure!(
            tts.sample_rate() == OUTPUT_RATE as i32,
            "Supertonic must produce {OUTPUT_RATE} Hz audio, got {} Hz",
            tts.sample_rate()
        );
        Ok(Self {
            root: root.to_path_buf(),
            parakeet: Arc::new(Mutex::new(parakeet)),
            tts: Mutex::new(tts),
        })
    }

    /// Create an independent Silero VAD and turn buffer sharing Parakeet.
    pub fn listener(&self) -> Result<Listener> {
        let vad = make_vad(&self.root, VAD_SILENCE_MS, VAD_THRESHOLD)?;
        Ok(Listener::shared(vad, self.parakeet.clone()))
    }

    /// Synthesize mono 44.1 kHz speech with the fixed voice and speed.
    pub fn synthesize(&self, text: &str) -> Result<Vec<f32>> {
        self.synthesize_measured(text)
            .map(|(samples, _, _)| samples)
    }

    /// Synthesize like [`Speech::synthesize`] and return whole-millisecond
    /// wall-clock timings: `(samples, lock_wait_ms, inference_ms)`.
    ///
    /// `lock_wait_ms` is the time spent waiting to acquire the shared
    /// synthesizer mutex. `inference_ms` is the time spent holding it for
    /// Supertonic synthesis, output validation and copying the samples,
    /// excluding lock wait. Both truncate sub-millisecond durations to 0.
    pub fn synthesize_measured(&self, text: &str) -> Result<(Vec<f32>, u64, u64)> {
        let lock_start = Instant::now();
        let synth = self
            .tts
            .lock()
            .map_err(|_| anyhow::anyhow!("speech synthesizer panicked"))?;
        let lock_wait_ms = elapsed_ms(lock_start);
        let inference_start = Instant::now();
        let audio = synth.synthesize(text, OUTPUT_VOICE, OUTPUT_SPEED)?;
        ensure!(
            audio.sample_rate() == OUTPUT_RATE as i32,
            "expected {OUTPUT_RATE} Hz mono output, got {} Hz",
            audio.sample_rate()
        );
        let samples = audio.samples().to_vec();
        let inference_ms = elapsed_ms(inference_start);
        Ok((samples, lock_wait_ms, inference_ms))
    }
}

#[derive(Debug)]
pub enum Transcript {
    Partial(String),
    Final(String),
}

/// Timing for the latest finalized input turn, in whole milliseconds.
///
/// Durations are truncated, not rounded. `speech_ms` and `endpoint_ms` are
/// audio-domain estimates derived from native Silero VAD segment offsets and
/// the number of samples fed; `queue_ms` and `inference_ms` are wall-clock
/// measurements around shared Parakeet decoding.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputMetrics {
    /// Duration of the native Silero speech segment, or an honest upper-bound
    /// fallback when no native segment was available.
    pub speech_ms: u64,
    /// Estimated audio between the native Silero segment end and the frame
    /// that triggered the endpoint (Silero's trailing-silence delay).
    pub endpoint_ms: u64,
    /// Wall-clock time spent waiting for the shared Parakeet recognizer lock.
    pub queue_ms: u64,
    /// Wall-clock Parakeet decoding time after acquiring that lock.
    pub inference_ms: u64,
}

#[derive(Clone, Copy)]
struct SegmentSpan {
    start: i64,
    samples: i64,
}

fn samples_to_ms(samples: u64) -> u64 {
    samples.saturating_mul(1000) / RATE as u64
}

/// Estimate audio-domain input metrics from the native Silero segment.
///
/// With a segment, `speech_ms` is the segment length and `endpoint_ms` is the
/// number of samples fed after the segment end up to the endpoint frame. If
/// no segment is available, `speech_ms` falls back to the post-onset sample
/// counter (an upper bound including trailing silence) and `endpoint_ms` is
/// 0 because the segment end is unknown.
fn estimate_input_metrics(
    segment: Option<SegmentSpan>,
    fed_samples: u64,
    fallback_samples: usize,
    queue_ms: u64,
    inference_ms: u64,
) -> InputMetrics {
    let (speech_ms, endpoint_ms) = match segment {
        Some(segment) => {
            let speech_samples = segment.samples.max(0) as u64;
            let segment_end = (segment.start.max(0) as u64).saturating_add(speech_samples);
            let endpoint_samples = fed_samples.saturating_sub(segment_end);
            (
                samples_to_ms(speech_samples),
                samples_to_ms(endpoint_samples),
            )
        }
        None => (samples_to_ms(fallback_samples as u64), 0),
    };
    InputMetrics {
        speech_ms,
        endpoint_ms,
        queue_ms,
        inference_ms,
    }
}

pub struct Listener {
    vad: VoiceActivityDetector,
    zipformer: Option<Zipformer>,
    parakeet: Option<Arc<Mutex<OfflineRecognizer>>>,
    samples: Vec<f32>,
    speaking: bool,
    diagnostics: bool,
    timing: bool,
    utterance_samples: usize,
    max_speech_samples: usize,
    fed_samples: u64,
    metrics: InputMetrics,
}

impl Listener {
    /// Number of mono 16 kHz samples expected by [`Listener::push`].
    #[allow(dead_code)]
    pub const WINDOW: usize = WINDOW;
    /// Input sample rate expected by [`Listener::push`].
    #[allow(dead_code)]
    pub const SAMPLE_RATE: u32 = RATE as u32;

    #[allow(dead_code)]
    fn shared(vad: VoiceActivityDetector, parakeet: Arc<Mutex<OfflineRecognizer>>) -> Self {
        Self {
            vad,
            zipformer: None,
            parakeet: Some(parakeet),
            samples: Vec::new(),
            speaking: false,
            diagnostics: false,
            timing: false,
            utterance_samples: 0,
            max_speech_samples: MAX_SPEECH_SAMPLES,
            fed_samples: 0,
            metrics: InputMetrics::default(),
        }
    }

    #[allow(dead_code)]
    pub(crate) fn new(
        root: &Path,
        silence_ms: u32,
        stt: Stt,
        compare: bool,
        threshold: f32,
        diagnostics: bool,
    ) -> Result<Self> {
        let vad = make_vad(root, silence_ms, threshold)?;
        if diagnostics {
            eprintln!("Silero: threshold {threshold}, endpoint {silence_ms} ms");
        }
        let zipformer = (compare || matches!(stt, Stt::Zipformer))
            .then(|| Zipformer::new(root))
            .transpose()?;
        let parakeet = (compare || matches!(stt, Stt::Parakeet))
            .then(|| parakeet(root))
            .transpose()?
            .map(|recognizer| Arc::new(Mutex::new(recognizer)));
        Ok(Self {
            vad,
            zipformer,
            parakeet,
            samples: Vec::new(),
            speaking: false,
            diagnostics,
            timing: true,
            utterance_samples: 0,
            max_speech_samples: MAX_SPEECH_SAMPLES,
            fed_samples: 0,
            metrics: InputMetrics::default(),
        })
    }

    pub fn speaking(&self) -> bool {
        self.speaking
    }

    /// Both recognizers share Silero's boundaries and 256 ms of pre-roll.
    /// Only Parakeet needs to retain a full utterance.
    pub fn push(&mut self, frame: &[f32]) -> Result<Option<Transcript>> {
        self.push_observed(frame, || {})
    }

    /// Like [`Listener::push`], but invokes `on_endpoint` once immediately
    /// before real Parakeet decoding when this frame finalizes a turn.
    ///
    /// The closure is not called for partial updates, non-final frames, or
    /// Zipformer-only listeners that never decode with Parakeet. A forced
    /// maximum-length endpoint is still a Parakeet finalization and calls it.
    /// It runs after Silero endpointing and before waiting for the shared
    /// Parakeet lock, so callers can record the endpoint instant without
    /// including inference-queue wait.
    pub fn push_observed(
        &mut self,
        frame: &[f32],
        on_endpoint: impl FnOnce(),
    ) -> Result<Option<Transcript>> {
        ensure!(frame.len() == WINDOW, "expected {WINDOW} samples");
        self.vad.accept_waveform(frame);
        self.fed_samples += frame.len() as u64;
        let mut segment = None;
        let mut ended = !self.vad.is_empty();
        if ended {
            segment = self.front_segment();
            self.vad.pop();
        }
        let onset = !self.speaking;
        if onset && !self.vad.detected() && !ended {
            if self.samples.len() == 8 * WINDOW {
                self.samples.drain(..WINDOW);
            }
            self.samples.extend_from_slice(frame);
            return Ok(None);
        }
        if self.diagnostics {
            if onset {
                eprintln!("Silero: speech started");
            }
            if ended {
                eprintln!("Silero: turn ended");
            }
        }
        self.speaking = !ended;
        if onset || self.parakeet.is_some() {
            self.samples.extend_from_slice(frame);
        }
        // Silero's max_speech_duration should end long utterances, but keep an
        // explicit bound so continuous speech cannot grow memory without limit.
        if !ended {
            self.utterance_samples += frame.len();
            if self.utterance_samples >= self.max_speech_samples {
                if self.diagnostics {
                    let seconds = self.max_speech_samples as f32 / RATE as f32;
                    eprintln!("Silero: forcing endpoint after {seconds:.1} s");
                }
                segment = self.force_endpoint();
                ended = true;
            }
        }
        let mut event = None;
        if let Some(zip) = &mut self.zipformer {
            let start = Instant::now();
            event = zip.push(if onset { &self.samples } else { frame }, ended)?;
            if let Some(Transcript::Final(text)) = &event
                && self.parakeet.is_some()
                && self.timing
            {
                eprintln!("Zipformer (finalize {:.0?}): {text}", start.elapsed());
            }
        }
        if self.parakeet.is_none() {
            if ended && matches!(&event, Some(Transcript::Final(_))) {
                self.metrics =
                    estimate_input_metrics(segment, self.fed_samples, self.utterance_samples, 0, 0);
            }
            self.samples.clear();
            if ended {
                self.utterance_samples = 0;
            }
            return Ok(event);
        }
        if ended {
            let metrics =
                estimate_input_metrics(segment, self.fed_samples, self.utterance_samples, 0, 0);
            on_endpoint();
            let start = Instant::now();
            let (text, queue_ms, inference_ms) = self.decode_measured(&self.samples)?;
            if self.timing {
                eprintln!(
                    "Parakeet: {:.0?} for {:.2}s input",
                    start.elapsed(),
                    self.samples.len() as f32 / RATE as f32
                );
            }
            if self.diagnostics && text.is_empty() {
                eprintln!("Parakeet: empty transcript");
            }
            self.metrics = InputMetrics {
                queue_ms,
                inference_ms,
                ..metrics
            };
            self.samples.clear();
            self.utterance_samples = 0;
            return Ok(Some(Transcript::Final(text)));
        }
        Ok(event)
    }

    /// Metrics from the latest finalized turn, or all zeros before one.
    ///
    /// Fields are whole milliseconds, truncated rather than rounded. The
    /// audio-domain estimates use native Silero VAD segment offsets:
    /// `speech_ms` is `segment.n()` samples at 16 kHz, and `endpoint_ms` is
    /// the samples fed after `segment.start() + segment.n()` up to the frame
    /// that triggered the endpoint (Silero's trailing-silence delay). A forced
    /// endpoint flushes the segment at the current fed position, so its
    /// `endpoint_ms` is 0. If no native segment is available, `speech_ms`
    /// falls back to the post-onset sample counter (an upper bound that
    /// includes trailing silence) and `endpoint_ms` is 0 because the segment
    /// end is unknown; no precision is invented.
    ///
    /// `queue_ms` is wall-clock time blocked acquiring the shared Parakeet
    /// mutex before this finalization's decode, and `inference_ms` is
    /// wall-clock time from lock acquisition through stream creation,
    /// waveform copy, decoding and result extraction. Both are 0 for a
    /// Zipformer-only finalization. Non-final frames, partials and failed
    /// decodes leave the previous value unchanged.
    #[allow(dead_code)]
    pub fn last_metrics(&self) -> InputMetrics {
        self.metrics
    }

    fn front_segment(&self) -> Option<SegmentSpan> {
        self.vad.front().map(|segment| SegmentSpan {
            start: segment.start(),
            samples: i64::from(segment.n()),
        })
    }

    fn force_endpoint(&mut self) -> Option<SegmentSpan> {
        self.vad.flush();
        let mut segment = None;
        while !self.vad.is_empty() {
            segment = self.front_segment().or(segment);
            self.vad.pop();
        }
        self.speaking = false;
        segment
    }

    fn decode_measured(&self, samples: &[f32]) -> Result<(String, u64, u64)> {
        let recognizer = self
            .parakeet
            .as_ref()
            .context("Parakeet is not configured")?;
        let lock_start = Instant::now();
        let recognizer = recognizer
            .lock()
            .map_err(|_| anyhow!("Parakeet recognizer panicked"))?;
        let queue_ms = elapsed_ms(lock_start);
        let inference_start = Instant::now();
        let text = transcribe(&recognizer, samples)?;
        let inference_ms = elapsed_ms(inference_start);
        Ok((text, queue_ms, inference_ms))
    }

    fn decode(&self, samples: &[f32]) -> Result<String> {
        self.decode_measured(samples).map(|(text, _, _)| text)
    }

    /// Decode without endpointing to isolate capture quality from VAD behavior.
    #[allow(dead_code)]
    pub(crate) fn decode_window(&self, samples: &[f32]) -> Result<String> {
        let start = Instant::now();
        let text = self.decode(samples)?;
        eprintln!(
            "Parakeet: {:.0?} for {:.2}s input",
            start.elapsed(),
            samples.len() as f32 / RATE as f32
        );
        Ok(text)
    }
}

struct Zipformer {
    stream: Option<OnlineStream>,
    recognizer: OnlineRecognizer,
    partial: String,
}

impl Zipformer {
    fn new(root: &Path) -> Result<Self> {
        let dir = root.join(ZIPFORMER);
        let part = |name: &str| {
            asset(
                &dir,
                &format!("{name}-epoch-99-avg-1-chunk-16-left-128.int8.onnx"),
            )
        };
        let mut config = OnlineRecognizerConfig::default();
        let model = &mut config.model_config;
        model.tokens = Some(asset(&dir, "tokens.txt")?);
        model.transducer.encoder = Some(part("encoder")?);
        model.transducer.decoder = Some(part("decoder")?);
        model.transducer.joiner = Some(part("joiner")?);
        model.num_threads = 2;
        config.enable_endpoint = false;
        let recognizer = OnlineRecognizer::create(&config).context("loading Zipformer")?;
        Ok(Self {
            recognizer,
            stream: None,
            partial: String::new(),
        })
    }

    fn push(&mut self, frame: &[f32], ended: bool) -> Result<Option<Transcript>> {
        let stream = self
            .stream
            .get_or_insert_with(|| self.recognizer.create_stream());
        stream.accept_waveform(RATE, frame);
        if ended {
            // Give the streaming encoder right context without waiting for more mic input.
            stream.accept_waveform(RATE, &[0.; 4800]);
            stream.input_finished();
        }
        if !ended && !self.recognizer.is_ready(stream) {
            return Ok(None);
        }
        while self.recognizer.is_ready(stream) {
            self.recognizer.decode(stream);
        }
        let result = self
            .recognizer
            .get_result(stream)
            .context("decoding Zipformer result")?;
        let text = result.text.trim().to_owned();
        if ended {
            self.stream = None;
            self.partial.clear();
            Ok(Some(Transcript::Final(text)))
        } else if text != self.partial {
            self.partial.clone_from(&text);
            Ok(Some(Transcript::Partial(text)))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_send<T: Send>() {}

    #[test]
    fn public_types_have_required_auto_traits() {
        assert_send_sync::<Speech>();
        assert_send::<Listener>();
    }

    #[test]
    fn input_metrics_copy_and_public_fields() {
        let metrics = InputMetrics {
            speech_ms: 1,
            endpoint_ms: 2,
            queue_ms: 3,
            inference_ms: 4,
        };
        let copy = metrics;
        assert_eq!(copy.speech_ms, 1);
        assert_eq!(copy.endpoint_ms, 2);
        assert_eq!(copy.queue_ms, 3);
        assert_eq!(copy.inference_ms, 4);
        assert_eq!(copy, metrics);
        assert_eq!(
            InputMetrics::default(),
            InputMetrics {
                speech_ms: 0,
                endpoint_ms: 0,
                queue_ms: 0,
                inference_ms: 0,
            }
        );
    }

    #[test]
    fn input_metrics_estimate_uses_native_segment_offsets() {
        let segment = SegmentSpan {
            start: 1024,
            samples: 60160,
        };
        let metrics = estimate_input_metrics(Some(segment), 67584, 0, 7, 120);
        assert_eq!(
            metrics,
            InputMetrics {
                speech_ms: 3760,
                endpoint_ms: 400,
                queue_ms: 7,
                inference_ms: 120,
            }
        );

        let short = estimate_input_metrics(
            Some(SegmentSpan {
                start: 0,
                samples: 15,
            }),
            15,
            0,
            0,
            0,
        );
        assert_eq!(short.speech_ms, 0);
        assert_eq!(short.endpoint_ms, 0);
        let one_ms = estimate_input_metrics(
            Some(SegmentSpan {
                start: 0,
                samples: 16,
            }),
            32,
            0,
            0,
            0,
        );
        assert_eq!(one_ms.speech_ms, 1);
        assert_eq!(one_ms.endpoint_ms, 1);

        let clamped = estimate_input_metrics(
            Some(SegmentSpan {
                start: 100,
                samples: 1000,
            }),
            500,
            0,
            0,
            0,
        );
        assert_eq!(clamped.speech_ms, 62);
        assert_eq!(clamped.endpoint_ms, 0);

        let fallback = estimate_input_metrics(None, 16000, 16000, 0, 0);
        assert_eq!(fallback.speech_ms, 1000);
        assert_eq!(fallback.endpoint_ms, 0);
    }

    #[test]
    fn speech_load_reports_missing_packs() {
        let root = std::env::temp_dir().join(format!(
            "celeste-voice-missing-packs-{}",
            std::process::id()
        ));
        let error = match Speech::load(&root) {
            Ok(_) => panic!("missing models must fail"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(message.contains("missing"), "{message}");
    }

    fn fixed_pack_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/voice-models")
    }

    fn fixed_packs_installed(root: &Path) -> bool {
        [
            "silero_vad.onnx",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/encoder.int8.onnx",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/decoder.int8.onnx",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/joiner.int8.onnx",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/tokens.txt",
            "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/test_wavs/en.wav",
            "sherpa-onnx-supertonic-3-tts-int8-2026-05-11/vocoder.int8.onnx",
            "sherpa-onnx-supertonic-3-tts-int8-2026-05-11/tts.json",
            "sherpa-onnx-supertonic-3-tts-int8-2026-05-11/voice.bin",
        ]
        .iter()
        .all(|name| root.join(name).is_file())
    }

    fn resample_to_16k(samples: &[f32], rate: i32) -> Vec<f32> {
        if rate == RATE {
            return samples.to_vec();
        }
        let step = rate as f64 / RATE as f64;
        let len = (samples.len() as f64 / step).round() as usize;
        (0..len)
            .map(|i| {
                let position = i as f64 * step;
                let index = position.floor() as usize;
                let fraction = (position - index as f64) as f32;
                let current = samples.get(index).copied().unwrap_or(0.);
                let next = samples.get(index + 1).copied().unwrap_or(current);
                current + (next - current) * fraction
            })
            .collect()
    }

    #[test]
    fn fixed_packs_round_trip_when_installed() -> Result<()> {
        let root = fixed_pack_root();
        if !fixed_packs_installed(&root) {
            eprintln!("skipping fixed pack test: {} is incomplete", root.display());
            return Ok(());
        }
        let speech = Speech::load(&root)?;
        assert_eq!(Speech::SAMPLE_RATE, 44_100);
        let samples = speech.synthesize("Hello from Celeste.")?;
        assert!(!samples.is_empty());
        assert!(samples.iter().all(|sample| sample.is_finite()));
        assert!(samples.len() >= (Speech::SAMPLE_RATE as usize) / 20);

        let wav = sherpa_onnx::Wave::read(
            root.join("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/test_wavs/en.wav")
                .to_str()
                .context("test wav path must be UTF-8")?,
        )
        .context("reading Parakeet test wav")?;
        let mut input = resample_to_16k(wav.samples(), wav.sample_rate());
        input.extend([0.; RATE as usize]);

        let mut first = speech.listener()?;
        let mut second = speech.listener()?;
        assert!(!first.speaking());
        assert!(!second.speaking());
        assert!(second.push(&[0.; WINDOW - 1]).is_err());

        let mut first_finals = Vec::new();
        for frame in input.as_chunks::<WINDOW>().0 {
            if let Some(Transcript::Final(text)) = first.push(frame)? {
                first_finals.push(text);
            }
        }
        assert!(!first.speaking());
        assert_eq!(first_finals.len(), 1, "{first_finals:?}");
        assert!(!first_finals[0].trim().is_empty());
        assert!(!second.speaking());

        let mut second_finals = Vec::new();
        for frame in input.as_chunks::<WINDOW>().0 {
            if let Some(Transcript::Final(text)) = second.push(frame)? {
                second_finals.push(text);
            }
        }
        assert!(!second.speaking());
        assert_eq!(second_finals, first_finals);
        Ok(())
    }

    #[test]
    fn fixed_packs_measure_server_inference_when_installed() -> Result<()> {
        let root = fixed_pack_root();
        if !fixed_packs_installed(&root) {
            eprintln!("skipping fixed pack test: {} is incomplete", root.display());
            return Ok(());
        }
        let speech = Speech::load(&root)?;

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let measured = std::thread::scope(|scope| -> Result<(Vec<f32>, u64, u64)> {
            let guard = speech.tts.lock().expect("synthesizer lock");
            let worker = scope.spawn(|| {
                let _ = started_tx.send(());
                speech.synthesize_measured("Hello from Celeste.")
            });
            started_rx.recv().expect("synthesis worker should start");
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(guard);
            worker.join().expect("synthesis thread panicked")
        });
        let (samples, lock_wait_ms, inference_ms) = measured?;
        assert!(!samples.is_empty());
        assert!(samples.iter().all(|sample| sample.is_finite()));
        assert!(samples.len() >= Speech::SAMPLE_RATE as usize / 20);
        assert!(
            lock_wait_ms >= 10,
            "expected queued synthesis wait, got {lock_wait_ms} ms"
        );
        assert!(inference_ms > 0, "expected measurable synthesis inference");

        let wav = sherpa_onnx::Wave::read(
            root.join("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/test_wavs/en.wav")
                .to_str()
                .context("test wav path must be UTF-8")?,
        )
        .context("reading Parakeet test wav")?;
        let mut input = resample_to_16k(wav.samples(), wav.sample_rate());
        input.extend([0.; RATE as usize]);

        let mut listener = speech.listener()?;
        assert_eq!(listener.last_metrics(), InputMetrics::default());
        let mut invalid_called = false;
        assert!(
            listener
                .push_observed(&[0.; WINDOW - 1], || invalid_called = true)
                .is_err()
        );
        assert!(!invalid_called);

        let frames = input.as_chunks::<WINDOW>().0;
        let (endpoint_tx, endpoint_rx) = std::sync::mpsc::channel();
        let observed = std::thread::scope(|scope| -> Result<(Vec<String>, InputMetrics, usize)> {
            let guard = speech.parakeet.lock().expect("Parakeet lock");
            let worker = scope.spawn(move || -> Result<(Vec<String>, InputMetrics, usize)> {
                let mut endpoint_calls = 0usize;
                let mut finals = Vec::new();
                let mut finalized = None;
                for frame in frames {
                    let result = listener.push_observed(frame, || {
                        endpoint_calls += 1;
                        let _ = endpoint_tx.send(());
                    })?;
                    match result {
                        Some(Transcript::Final(text)) => {
                            finals.push(text);
                            finalized = Some(listener.last_metrics());
                        }
                        Some(Transcript::Partial(_)) => {
                            panic!("Parakeet-only listener returned a partial")
                        }
                        None => {
                            if finals.is_empty() {
                                assert_eq!(listener.last_metrics(), InputMetrics::default());
                            } else {
                                assert_eq!(Some(listener.last_metrics()), finalized);
                            }
                        }
                    }
                    assert_eq!(endpoint_calls, finals.len());
                }
                let finalized = finalized.expect("expected a final transcript");
                let mut extra_called = false;
                assert!(
                    listener
                        .push_observed(&[0.; WINDOW], || extra_called = true)?
                        .is_none()
                );
                assert!(!extra_called);
                assert_eq!(listener.last_metrics(), finalized);
                Ok((finals, finalized, endpoint_calls))
            });
            match endpoint_rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(()) => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    drop(guard);
                }
                Err(error) => {
                    drop(guard);
                    panic!("endpoint callback did not run before decode: {error}");
                }
            }
            worker.join().expect("listener thread panicked")
        });
        let (finals, metrics, endpoint_calls) = observed?;
        assert_eq!(endpoint_calls, 1);
        assert_eq!(finals.len(), 1, "{finals:?}");
        assert!(!finals[0].trim().is_empty());
        assert!(
            metrics.speech_ms > 0 && metrics.speech_ms < 5_000,
            "{metrics:?}"
        );
        assert!((300..=500).contains(&metrics.endpoint_ms), "{metrics:?}");
        assert!(
            metrics.queue_ms >= 10,
            "expected queued Parakeet wait: {metrics:?}"
        );
        assert!(metrics.inference_ms > 0, "{metrics:?}");
        Ok(())
    }

    #[test]
    fn fixed_packs_force_bounded_long_input_when_installed() -> Result<()> {
        let root = fixed_pack_root();
        if !fixed_packs_installed(&root) {
            eprintln!("skipping fixed pack test: {} is incomplete", root.display());
            return Ok(());
        }
        let speech = Speech::load(&root)?;
        let wav = sherpa_onnx::Wave::read(
            root.join("sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8/test_wavs/en.wav")
                .to_str()
                .context("test wav path must be UTF-8")?,
        )
        .context("reading Parakeet test wav")?;
        let speech16 = resample_to_16k(wav.samples(), wav.sample_rate());
        let mut input = Vec::new();
        for _ in 0..2 {
            input.extend_from_slice(&speech16);
        }
        input.extend([0.; RATE as usize]);

        let mut listener = speech.listener()?;
        listener.max_speech_samples = 2 * RATE as usize;
        let mut finals = Vec::new();
        let mut first_final_frame = None;
        for (frame_index, frame) in input.as_chunks::<WINDOW>().0.iter().enumerate() {
            if let Some(Transcript::Final(text)) = listener.push(frame)? {
                finals.push(text);
                first_final_frame.get_or_insert(frame_index);
            }
        }
        let first = first_final_frame.context("expected a bounded final transcript")?;
        assert!(
            first * WINDOW < speech16.len(),
            "final arrived at frame {first}"
        );
        assert!(
            finals.len() >= 2,
            "expected continued turns after the cap: {finals:?}"
        );
        assert!(!listener.speaking());
        Ok(())
    }

    #[test]
    #[ignore = "requires models.sh assets"]
    fn consecutive_turns_with_each_backend_and_comparison() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/voice-models");
        let wav =
            sherpa_onnx::Wave::read(&asset(&root.join(ZIPFORMER), "test_wavs/0.wav")?).unwrap();
        assert_eq!(wav.sample_rate(), RATE);
        let mut input = wav.samples().to_vec();
        input.extend([0.; 16000]);
        for (stt, compare) in [
            (Stt::Zipformer, false),
            (Stt::Parakeet, false),
            (Stt::Parakeet, true),
        ] {
            let mut listener = Listener::new(&root, 400, stt, compare, 0.55, false)?;
            if matches!(stt, Stt::Parakeet) && !compare {
                assert!(
                    listener
                        .decode_window(&input)?
                        .to_lowercase()
                        .contains("yellow lamps")
                );
            }
            for _ in 0..2 {
                let mut finals = vec![];
                let mut partial = false;
                for frame in input.as_chunks::<WINDOW>().0 {
                    match listener.push(frame)? {
                        Some(Transcript::Partial(_)) => partial = true,
                        Some(Transcript::Final(text)) => finals.push(text),
                        None => (),
                    }
                }
                eprintln!("{finals:?}");
                assert_eq!(partial, compare || matches!(stt, Stt::Zipformer));
                assert!(!listener.speaking());
                assert_eq!(finals.len(), 1);
                assert!(finals[0].to_lowercase().contains("yellow lamps"));
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires models.sh assets"]
    fn kokoro_loads() -> Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/voice-models");
        let synth = crate::tts::Synth::load(&root, crate::tts::Engine::Kokoro)?;
        assert!(synth.count() > 0);
        Ok(())
    }
}

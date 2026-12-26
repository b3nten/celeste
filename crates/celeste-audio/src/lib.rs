#![cfg(feature = "devices")]

//! Microphone capture and speaker playback.
//!
//! Both directions cross the realtime boundary through a bounded `rtrb` ring
//! buffer: the cpal callbacks only touch ring-buffer state and atomics (no
//! allocation, no locks, no blocking), while resampling, chunking and the user
//! callbacks run on the calling thread.
//!
//! Device-backed functionality requires the `devices` feature.

mod resample;

use resample::Resampler;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, FromSample, InputCallbackInfo, OutputCallbackInfo, SampleFormat, SizedSample, Stream,
    StreamConfig, StreamError,
};
use rtrb::{Consumer, Producer, RingBuffer};

#[cfg(target_os = "macos")]
mod apple;

/// Sample rate of the mono chunks delivered by [`listen`] and [`Capture`].
pub const TARGET_RATE: u32 = 16_000;
/// Number of mono samples in each chunk delivered by [`listen`] and [`Capture`].
pub const CHUNK_SAMPLES: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// OS default devices, no built-in echo cancellation (headphones or external AEC).
    Raw,
    /// Apple VoiceProcessingIO: microphone and speaker in one echo-cancelling unit.
    #[cfg(target_os = "macos")]
    Native,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Options {
    /// Defaults to native for macOS chat, raw otherwise.
    pub audio: Option<Mode>,
    /// Show microphone peak level, including during speaker playback.
    pub meter: bool,
}

type ErrorSlot = Arc<Mutex<Option<String>>>;

/// Dispatch a generic stream builder on the runtime sample format.
macro_rules! dispatch_build {
    ($format:expr, $build:ident, $($arg:expr),+ $(,)?) => {
        match $format {
            SampleFormat::F32 => $build::<f32>($($arg),+),
            SampleFormat::F64 => $build::<f64>($($arg),+),
            SampleFormat::I8 => $build::<i8>($($arg),+),
            SampleFormat::I16 => $build::<i16>($($arg),+),
            SampleFormat::I32 => $build::<i32>($($arg),+),
            SampleFormat::I64 => $build::<i64>($($arg),+),
            SampleFormat::U8 => $build::<u8>($($arg),+),
            SampleFormat::U16 => $build::<u16>($($arg),+),
            SampleFormat::U32 => $build::<u32>($($arg),+),
            SampleFormat::U64 => $build::<u64>($($arg),+),
            other => bail!("unsupported audio sample format: {other}"),
        }
    };
}

#[cfg(target_os = "macos")]
fn microphone_access() -> Result<()> {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_av_foundation::{AVAuthorizationStatus as Status, AVCaptureDevice, AVMediaTypeAudio};

    // SAFETY: AVMediaTypeAudio is Apple's immutable audio media type constant,
    // valid for both capture authorization calls. The block owns its sender.
    let audio = unsafe { AVMediaTypeAudio }.context("AVFoundation audio unavailable")?;
    let granted = match unsafe { AVCaptureDevice::authorizationStatusForMediaType(audio) } {
        Status::Authorized => true,
        Status::Restricted => bail!("macOS restricts microphone access on this account"),
        Status::NotDetermined => {
            eprintln!("Requesting microphone access from macOS…");
            let (tx, rx) = std::sync::mpsc::channel();
            let callback = RcBlock::new(move |allowed: Bool| {
                let _ = tx.send(allowed.as_bool());
            });
            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(audio, &callback)
            };
            rx.recv_timeout(Duration::from_secs(90))
                .context("no response to macOS microphone prompt")?
        }
        _ => false,
    };
    if !granted {
        bail!(
            "microphone access denied. In System Settings → Privacy & Security → Microphone, enable the terminal or IDE running Celeste, then quit and reopen it."
        );
    }
    eprintln!("Microphone permission: granted");
    Ok(())
}

/// Capture from the default input device, calling `on_audio` on the calling
/// thread with consecutive mono 16 kHz chunks of 512 samples (32 ms).
///
/// Blocks until `on_audio` returns an error or the capture stream fails.
/// Capture overruns (the consumer falling behind) drop samples and are
/// reported on stderr rather than failing the stream.
pub fn listen(
    options: &Options,
    on_audio: impl FnMut(&[f32]) -> Result<std::ops::ControlFlow<()>>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    if matches!(options.audio, Some(Mode::Native)) {
        let (capture, _output) = duplex(options, 48000, Arc::new(AtomicU64::new(0)))?;
        return capture.run(options.meter, on_audio);
    }
    #[cfg(target_os = "macos")]
    microphone_access()?;
    raw_capture(None)?.run(options.meter, on_audio)
}

/// Hold device lifetimes on the opening thread; only the queue producer goes to TTS.
pub struct Capture {
    _devices: Box<dyn std::any::Any>,
    consumer: Consumer<f32>,
    rate: u32,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
    errors: ErrorSlot,
    playing: Option<Arc<AtomicBool>>,
}

pub fn duplex(
    options: &Options,
    rate: i32,
    generation: Arc<AtomicU64>,
) -> Result<(Capture, Playback)> {
    #[cfg(target_os = "macos")]
    microphone_access()?;
    #[cfg(target_os = "macos")]
    let default_mode = Mode::Native;
    #[cfg(not(target_os = "macos"))]
    let default_mode = Mode::Raw;
    match options.audio.unwrap_or(default_mode) {
        Mode::Raw => {
            eprintln!("Raw audio: use headphones or an external echo-cancelled device pair.");
            let (output, stream) = Playback::raw(rate, generation)?;
            let mut capture = raw_capture(Some(stream))?;
            capture.playing = Some(output.active.clone());
            Ok((capture, output))
        }
        #[cfg(target_os = "macos")]
        Mode::Native => {
            const HZ: u32 = 48000;
            let (mut producer, consumer) = RingBuffer::new(2 * HZ as usize);
            let dropped = Arc::new(AtomicU64::new(0));
            let counter = dropped.clone();
            let failed = Arc::new(AtomicBool::new(false));
            let errors = ErrorSlot::default();
            let (output, mut renderer) = Playback::pair(rate, HZ, generation, errors.clone())?;
            let unit = apple::open(
                move |samples| downmix_into(samples, 1, &mut producer, &counter),
                move |samples| renderer.render(samples, 1),
                failed.clone(),
            )
            .context(
                "starting Apple voice processing (use --audio raw with headphones to bypass)",
            )?;
            eprintln!("Apple VoiceProcessingIO: echo cancellation enabled, 48 kHz mono");
            Ok((
                Capture {
                    _devices: Box::new(unit),
                    consumer,
                    rate: HZ,
                    dropped,
                    failed,
                    errors,
                    playing: Some(output.active.clone()),
                },
                output,
            ))
        }
    }
}

fn raw_capture(output: Option<Stream>) -> Result<Capture> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no default audio input device"))?;
    let supported = device
        .default_input_config()
        .context("failed to query default input config")?;
    let sample_format = supported.sample_format();
    let config = supported.config();
    let rate = config.sample_rate;
    let name = device
        .description()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|_| "default".into());
    eprintln!(
        "Input: {name} ({rate} Hz, {} channels, {sample_format})",
        config.channels
    );

    // Two seconds of mono audio at the device rate. If the consumer falls
    // behind, the callback drops new samples instead of blocking.
    let (producer, consumer) = RingBuffer::<f32>::new((rate as usize * 2).max(2));
    let dropped = Arc::new(AtomicU64::new(0));
    let err_slot: ErrorSlot = Arc::new(Mutex::new(None));
    let stream = dispatch_build!(
        sample_format,
        build_input,
        &device,
        &config,
        producer,
        dropped.clone(),
        err_slot.clone(),
    )?;
    stream.play().context("failed to start input stream")?;

    Ok(Capture {
        _devices: Box::new((stream, output)),
        consumer,
        rate,
        dropped,
        errors: err_slot,
        failed: Arc::default(),
        playing: None,
    })
}

impl Capture {
    /// Capture from the opened device until `on_audio` returns an error or
    /// breaks the control flow, or the capture stream fails.
    pub fn run(
        self,
        meter: bool,
        on_audio: impl FnMut(&[f32]) -> Result<std::ops::ControlFlow<()>>,
    ) -> Result<()> {
        self.run_until(meter, &AtomicBool::new(false), on_audio)
    }

    /// Like [`Self::run`], but also returns `Ok(())` promptly when `stop`
    /// becomes true. The flag is checked between samples, so stopping does not
    /// wait for microphone audio to arrive or for another chunk to fill.
    pub fn run_until(
        self,
        meter: bool,
        stop: &AtomicBool,
        mut on_audio: impl FnMut(&[f32]) -> Result<std::ops::ControlFlow<()>>,
    ) -> Result<()> {
        let Capture {
            _devices,
            mut consumer,
            rate,
            dropped,
            failed,
            errors: err_slot,
            playing,
        } = self;
        let mut during_playback = false;
        let mut resampler = if rate == TARGET_RATE {
            None
        } else {
            Some(Resampler::new(rate, TARGET_RATE).ok_or_else(|| {
                anyhow!("failed to create resampler ({rate} Hz -> {TARGET_RATE} Hz)")
            })?)
        };
        let mut scratch = vec![0.0f32; 4096];

        let mut pending: Vec<f32> = Vec::with_capacity(CHUNK_SAMPLES * 2);
        let mut last_input = Instant::now();
        let mut started = false;
        let mut peak = 0_f32;
        let mut energy = 0_f64;
        let mut count = 0;
        let mut silent = false;

        loop {
            if stop.load(Ordering::Acquire) {
                return Ok(());
            }
            if failed.load(Ordering::Acquire) {
                bail!(
                    "voice processing callback failed; check the default input and output devices"
                );
            }
            if let Some(err) = take_stream_error(&err_slot) {
                bail!("audio input stream error: {err}");
            }
            let overruns = dropped.swap(0, Ordering::Relaxed);
            if overruns > 0 {
                eprintln!("audio input overrun: dropped {overruns} samples");
            }
            let (popped, _) = consumer.pop_partial_slice(&mut scratch);
            if popped.is_empty() {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if last_input.elapsed() > Duration::from_secs(5) {
                    bail!("no microphone samples for 5 seconds. Check the default input device");
                }
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            last_input = Instant::now();
            let resampled;
            let samples: &[f32] = match &mut resampler {
                Some(resampler) => {
                    resampled = resampler.process(popped);
                    &resampled
                }
                None => popped,
            };
            if !started && !samples.is_empty() {
                started = true;
                eprintln!("Listening (Ctrl-C to stop)");
            }
            for sample in samples {
                peak = peak.max(sample.abs());
                energy += f64::from(*sample).powi(2);
            }
            during_playback |= playing.as_ref().is_some_and(|p| p.load(Ordering::Relaxed));
            count += samples.len();
            if count >= TARGET_RATE as usize {
                if peak == 0.0 {
                    if meter || !silent {
                        eprintln!(
                            "Input: digital silence. Check mute and the default input device"
                        );
                    }
                } else if meter || silent {
                    let label = if during_playback { " (playback)" } else { "" };
                    let rms_db = 10.0 * (energy / count as f64).log10();
                    eprintln!(
                        "Input{label}: peak {:.1} dBFS, RMS {rms_db:.1} dBFS",
                        20.0 * peak.log10()
                    );
                }
                during_playback = false;
                silent = peak == 0.0;
                count = 0;
                peak = 0.0;
                energy = 0.;
            }
            pending.extend_from_slice(samples);
            while pending.len() >= CHUNK_SAMPLES {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if on_audio(&pending[..CHUNK_SAMPLES])?.is_break() {
                    return Ok(());
                }
                pending.drain(..CHUNK_SAMPLES);
            }
        }
    }
}

mod playback;
pub use playback::{Playback, Renderer};

pub fn play(samples: &[f32], rate: i32) -> Result<()> {
    if samples.is_empty() {
        return Ok(());
    }
    let (mut playback, _device) = Playback::raw(rate, Arc::new(AtomicU64::new(1)))?;
    // Trailing silence keeps the stream running until the last real frame has
    // actually reached the device.
    let tail = (rate as usize / 10).max(1);
    let expected = Duration::from_secs_f64((samples.len() + tail) as f64 / rate as f64);
    let deadline = Instant::now() + expected + Duration::from_secs(5);
    playback.enqueue(1, samples)?;
    playback.enqueue(1, &vec![0.0f32; tail])?;
    playback.finish(1)?;
    loop {
        if playback.drained()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("audio playback timed out after {expected:?}");
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn record_stream_error(slot: &ErrorSlot, err: StreamError) {
    // Underruns/overruns are transient glitches; anything else is fatal.
    if matches!(err, StreamError::BufferUnderrun) {
        return;
    }
    if let Ok(mut guard) = slot.lock()
        && guard.is_none()
    {
        *guard = Some(err.to_string());
    }
}

fn take_stream_error(slot: &ErrorSlot) -> Option<String> {
    slot.lock().ok().and_then(|mut guard| guard.take())
}

/// Clamp to a range every cpal sample format can represent: `dasp_sample`'s
/// float-to-integer conversions overflow at exactly `1.0`.
fn clamp_sample(sample: f32) -> f32 {
    sample.clamp(-1.0, 0.999_99)
}

/// Downmix interleaved `T` frames to mono `f32` and push them into `producer`.
///
/// Runs inside the realtime callback: no allocation and no blocking. Samples
/// that do not fit in the ring buffer are counted in `dropped`.
fn downmix_into<T>(data: &[T], channels: usize, producer: &mut Producer<f32>, dropped: &AtomicU64)
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    let scale = 1.0 / channels as f32;
    for frame in data.chunks_exact(channels) {
        let mut sum = 0.0f32;
        for &sample in frame {
            sum += sample.to_sample::<f32>();
        }
        if producer.push(sum * scale).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn build_input<T>(
    device: &Device,
    config: &StreamConfig,
    mut producer: Producer<f32>,
    dropped: Arc<AtomicU64>,
    err_slot: ErrorSlot,
) -> Result<Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let stream = device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _: &InputCallbackInfo| {
                downmix_into(data, channels, &mut producer, &dropped);
            },
            move |err: StreamError| record_stream_error(&err_slot, err),
            None,
        )
        .context("failed to build input stream")?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::Sample;
    use std::ops::ControlFlow;

    fn capture(consumer: Consumer<f32>) -> Capture {
        Capture {
            _devices: Box::new(()),
            consumer,
            rate: TARGET_RATE,
            dropped: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicBool::new(false)),
            errors: ErrorSlot::default(),
            playing: None,
        }
    }

    #[test]
    fn run_until_stops_immediately_without_samples() {
        let (_producer, consumer) = RingBuffer::<f32>::new(16);
        let stop = AtomicBool::new(true);
        let mut calls = 0;
        capture(consumer)
            .run_until(false, &stop, |_| {
                calls += 1;
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(calls, 0);
    }

    #[test]
    fn run_until_stops_without_samples_arriving() {
        let (_producer, consumer) = RingBuffer::<f32>::new(16);
        let stop = Arc::new(AtomicBool::new(false));
        let setter = stop.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            setter.store(true, Ordering::Release);
        });
        let start = Instant::now();
        capture(consumer)
            .run_until(false, &stop, |_| Ok(ControlFlow::Continue(())))
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(4));
        thread.join().unwrap();
    }

    #[test]
    fn run_until_stops_between_chunks_when_requested() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(2048);
        for _ in 0..(CHUNK_SAMPLES * 2) {
            assert!(producer.push(0.5).is_ok());
        }
        let stop = AtomicBool::new(false);
        let mut chunks = 0;
        capture(consumer)
            .run_until(false, &stop, |frame| {
                assert_eq!(frame.len(), CHUNK_SAMPLES);
                assert!(frame.iter().all(|&sample| sample == 0.5));
                chunks += 1;
                stop.store(true, Ordering::Release);
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        assert_eq!(chunks, 1);
    }

    #[test]
    fn downmix_averages_channels_and_counts_drops() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(2);
        let dropped = AtomicU64::new(0);
        downmix_into(
            &[1.0f32, 0.0, 0.5, 0.5, 0.25, 0.75],
            2,
            &mut producer,
            &dropped,
        );
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(consumer.pop(), Ok(0.5));
        assert_eq!(consumer.pop(), Ok(0.5));
        assert!(consumer.pop().is_err());
    }

    #[test]
    fn downmix_converts_integer_samples() {
        let (mut producer, mut consumer) = RingBuffer::<f32>::new(2);
        let dropped = AtomicU64::new(0);
        downmix_into(&[i16::MAX, i16::MAX], 2, &mut producer, &dropped);
        let sample = consumer.pop().unwrap();
        assert!((sample - 1.0).abs() < 1e-3, "got {sample}");
    }

    #[test]
    fn clamp_keeps_integer_conversions_in_range() {
        assert_eq!(i16::from_sample(clamp_sample(1.5)), i16::MAX);
        assert_eq!(i16::from_sample(clamp_sample(-1.5)), i16::MIN);
        assert_eq!(i8::from_sample(clamp_sample(1.0)), i8::MAX);
        assert_eq!(u8::from_sample(clamp_sample(1.0)), u8::MAX);
        assert_eq!(f32::from_sample(clamp_sample(0.5)), 0.5);
    }
}

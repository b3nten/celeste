//! Device attachment for the high-level assistant. The socket driver owns the
//! queues; dropping either the attachment or the assistant stops both devices.
#[cfg(test)]
mod tests;
mod timing;
use super::{AssistantEvent, Observation, closed, invalid};
use crate::{Result, VoiceSender};
use celeste_audio::{Mode, Playback};
use celeste_protocol::voice::{Command, Event, INPUT_SAMPLES, OUTPUT_RATE};
use std::{
    collections::VecDeque,
    io,
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU32, AtomicU64,
            Ordering::{Acquire, Release},
        },
        mpsc as sync,
    },
    thread,
    time::{Duration, Instant},
};
use timing::{Diagnostics, PlaybackCounters};
use tokio::sync::{broadcast, mpsc, oneshot};

const _: () = assert!(
    INPUT_SAMPLES == celeste_audio::CHUNK_SAMPLES
        && celeste_audio::TARGET_RATE == celeste_protocol::voice::INPUT_RATE
);

#[derive(Clone, Copy, Debug, Default)]
pub struct AudioOptions {
    /// Defaults to native echo cancellation on macOS, raw devices elsewhere.
    pub audio: Option<Mode>,
    pub meter: bool,
    /// Emit a consolidated diagnostic report after playback or interruption.
    pub timings: bool,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    muted: AtomicBool,
    generation: Arc<AtomicU64>,
}
impl Shared {
    fn stop(&self) {
        self.stop.store(true, Release);
        self.generation.store(0, Release);
    }
    fn current(&self, id: u64) -> bool {
        !self.stop.load(Acquire) && self.generation.load(Acquire) == id
    }
}

/// Keep this guard alive while using the microphone and speakers. Dropping it
/// detaches audio, not the conversation. Mute affects input; pause affects output.
#[must_use]
pub struct AudioHandle {
    shared: Arc<Shared>,
    paused: Arc<AtomicBool>,
    level: Arc<AtomicU32>,
    // Wakes the driver on drop, even when the microphone isn't producing frames.
    _detach: oneshot::Sender<()>,
}
impl AudioHandle {
    /// Send silence instead of microphone samples, allowing VAD to endpoint.
    pub fn mute(&self) {
        self.shared.muted.store(true, Release);
    }
    pub fn unmute(&self) {
        self.shared.muted.store(false, Release);
    }
    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Acquire)
    }
    /// Pause local rendering, not server generation. If the bounded playback
    /// buffer fills, the response is interrupted instead of dropping a phrase.
    pub fn pause(&self) {
        self.paused.store(true, Release);
    }
    pub fn resume(&self) {
        self.paused.store(false, Release);
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Acquire)
    }
    pub fn is_stopped(&self) -> bool {
        self.shared.stop.load(Acquire)
    }
    /// Linear RMS of the latest rendered audio (0..1), for reactive visuals.
    pub fn output_level(&self) -> f32 {
        if self.is_stopped() || self.is_paused() {
            0.0
        } else {
            f32::from_bits(self.level.load(Acquire)).clamp(0.0, 1.0)
        }
    }
}
impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.shared.stop();
    }
}

pub(super) struct Port {
    attach: mpsc::Sender<Device>,
    available: Arc<tokio::sync::Semaphore>,
}
pub(super) struct Driver {
    attach: mpsc::Receiver<Device>,
    device: Option<Device>,
}
pub(super) fn channel() -> (Port, Driver) {
    let (tx, attach) = mpsc::channel(1);
    (
        Port {
            attach: tx,
            available: Arc::new(tokio::sync::Semaphore::new(1)),
        },
        Driver {
            attach,
            device: None,
        },
    )
}

impl Port {
    pub(super) async fn open(&self, options: AudioOptions) -> Result<AudioHandle> {
        if self.attach.is_closed() {
            return Err(closed());
        }
        // Acquire before requesting permission or opening a second hardware unit.
        let permit = self
            .available
            .clone()
            .try_acquire_owned()
            .map_err(|_| invalid("audio already attached or shutting down"))?;
        let (ready, opened) = oneshot::channel();
        let (accept, accepted) = oneshot::channel();
        thread::Builder::new()
            .name("celeste-capture".into())
            .spawn(move || {
                let _permit = permit;
                let shared = Arc::new(Shared::default());
                let settings = celeste_audio::Options {
                    audio: options.audio,
                    meter: options.meter,
                };
                let (capture, playback) = match celeste_audio::duplex(
                    &settings,
                    OUTPUT_RATE as i32,
                    shared.generation.clone(),
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = ready.send(Err(io::Error::other(e)));
                        return;
                    }
                };
                let (handle, mut device, worker) = pair(shared.clone(), playback, options.timings);
                device.accept = Some(accept);
                let (mic, frames) = mpsc::channel(16);
                device.mic = Some(frames);
                let feedback = worker.feedback.clone();
                let playback_thread = match thread::Builder::new()
                    .name("celeste-playback".into())
                    .spawn(move || worker.run())
                {
                    Ok(thread) => thread,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                if ready.send(Ok((handle, device))).is_ok() {
                    let result = capture.run_until(settings.meter, &shared.stop, |samples| {
                        let samples = if shared.muted.load(Acquire) {
                            vec![0.; INPUT_SAMPLES]
                        } else {
                            samples.to_vec()
                        };
                        match mic.try_send(samples) {
                            Ok(()) => Ok(ControlFlow::Continue(())),
                            Err(mpsc::error::TrySendError::Closed(_)) => Ok(ControlFlow::Break(())),
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                Err(io::Error::other("microphone queue overrun").into())
                            }
                        }
                    });
                    if let Err(e) = result {
                        let _ = feedback.blocking_send(Update::Failed(e.to_string()));
                    }
                }
                shared.stop();
                let _ = playback_thread.join();
            })?;
        let (handle, device) = opened.await.map_err(|_| closed())??;
        self.attach.send(device).await.map_err(|_| closed())?;
        accepted.await.map_err(|_| closed())??;
        Ok(handle)
    }
}

pub(super) struct Device {
    shared: Arc<Shared>,
    accept: Option<oneshot::Sender<Result<()>>>,
    detached: oneshot::Receiver<()>,
    mic: Option<mpsc::Receiver<Vec<f32>>>,
    output: sync::SyncSender<Item>,
    updates: mpsc::Receiver<Update>,
    timing: Option<Diagnostics>,
    rate: u64,
    underruns: Arc<AtomicU64>,
    starved: Arc<AtomicU64>,
}
impl Drop for Device {
    fn drop(&mut self) {
        self.shared.stop();
    }
}
impl Device {
    fn counters(&self) -> PlaybackCounters {
        PlaybackCounters {
            underruns: self.underruns.load(Acquire),
            underrun_frames: self
                .starved
                .load(Acquire)
                .saturating_mul(u64::from(OUTPUT_RATE))
                / self.rate,
        }
    }
}

enum Item {
    Audio(u64, Vec<f32>, Instant),
    Marker(u64, u64),
    End(u64),
}
pub(super) enum Update {
    Played(u64, u64),
    Started(u64, u64),
    Finished(u64),
    Failed(String),
}
struct Worker {
    output: Playback,
    shared: Arc<Shared>,
    queue: sync::Receiver<Item>,
    feedback: mpsc::Sender<Update>,
}

fn pair(shared: Arc<Shared>, output: Playback, timings: bool) -> (AudioHandle, Device, Worker) {
    let (detach, detached) = oneshot::channel();
    let (feedback, updates) = mpsc::channel(32);
    let (tx, queue) = sync::sync_channel(32);
    let handle = AudioHandle {
        shared: shared.clone(),
        paused: output.pause_flag(),
        level: output.level(),
        _detach: detach,
    };
    let device = Device {
        shared: shared.clone(),
        accept: None,
        detached,
        mic: None,
        output: tx,
        updates,
        timing: timings.then(Diagnostics::new),
        rate: output.output_rate().into(),
        underruns: output.underruns(),
        starved: output.underrun_frames(),
    };
    (
        handle,
        device,
        Worker {
            output,
            shared,
            queue,
            feedback,
        },
    )
}

impl Worker {
    fn run(mut self) {
        if let Err(error) = self.play() {
            let _ = self
                .feedback
                .blocking_send(Update::Failed(error.to_string()));
        }
    }
    fn play(&mut self) -> io::Result<()> {
        let mut pending = VecDeque::new();
        let mut start = None;
        let mut end = None;
        let mut last = 0;
        while !self.shared.stop.load(Acquire) {
            let wait = if pending.is_empty() && start.is_none() && end.is_none() {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(2)
            };
            match self.queue.recv_timeout(wait) {
                Err(sync::RecvTimeoutError::Disconnected) => break,
                Err(sync::RecvTimeoutError::Timeout) => (),
                Ok(item) => {
                    let id = match &item {
                        Item::Audio(id, ..) | Item::Marker(id, ..) | Item::End(id) => *id,
                    };
                    if !self.shared.current(id) {
                        continue;
                    }
                    let result = match item {
                        Item::Audio(_, samples, at) => {
                            if id != last {
                                start = Some((id, at));
                                last = id;
                            }
                            self.output.enqueue(id, &samples)
                        }
                        Item::Marker(_, segment) => self
                            .output
                            .enqueue_marker(id)
                            .map(|ticket| pending.push_back((ticket, id, segment))),
                        Item::End(_) => self.output.finish(id).map(|_| end = Some(id)),
                    };
                    if self.shared.current(id) {
                        result.map_err(io::Error::other)?;
                    }
                }
            }
            if let Some((id, at)) = start {
                if !self.shared.current(id) {
                    start = None;
                } else if self.output.started(id) {
                    let _ = self
                        .feedback
                        .blocking_send(Update::Started(id, at.elapsed().as_millis() as u64));
                    start = None;
                }
            }
            while let Some(&(ticket, id, segment)) = pending.front() {
                if self.shared.current(id) {
                    if ticket > self.output.completed() {
                        break;
                    }
                    let _ = self.feedback.blocking_send(Update::Played(id, segment));
                }
                pending.pop_front();
            }
            if let Some(id) = end {
                if !self.shared.current(id) {
                    end = None;
                } else if pending.is_empty() {
                    match self.output.drained() {
                        Ok(true) => {
                            let _ = self.feedback.blocking_send(Update::Finished(id));
                            end = None;
                        }
                        Err(e) if self.shared.current(id) => return Err(io::Error::other(e)),
                        _ => (),
                    }
                }
            }
        }
        Ok(())
    }
}

fn timing(events: &broadcast::Sender<Observation>, report: Option<String>) {
    if let Some(value) = report {
        let _ = events.send(Ok(AssistantEvent::Timing(value)));
    }
}

pub(super) enum Input {
    Attach(Option<Box<Device>>),
    Mic(Option<Vec<f32>>),
    Update(Option<Update>),
    Detach,
}
impl Driver {
    pub(super) async fn recv(&mut self) -> Input {
        if let Some(device) = &mut self.device {
            tokio::select! {
                biased;
                _=&mut device.detached=>Input::Detach,
                update=device.updates.recv()=>Input::Update(update),
                attach=self.attach.recv()=>Input::Attach(attach.map(Box::new)),
                samples=async {match &mut device.mic {Some(mic)=>mic.recv().await,None=>std::future::pending().await}}=>Input::Mic(samples),
            }
        } else {
            Input::Attach(self.attach.recv().await.map(Box::new))
        }
    }
    pub(super) async fn pump(
        &mut self,
        input: Input,
        tx: &mut VoiceSender,
        events: &broadcast::Sender<Observation>,
    ) -> Result<()> {
        match input {
            Input::Attach(Some(mut device)) => {
                let ready = device.accept.take().expect("attachment handshake");
                if self.device.is_some() {
                    let _ = ready.send(Err(invalid("audio already attached")));
                } else if ready.send(Ok(())).is_ok() {
                    self.device = Some(*device);
                }
            }
            Input::Attach(None) => return Err(closed()),
            Input::Detach => {
                let active = self.device.take().is_some();
                if active {
                    tx.interrupt().await?;
                }
            }
            Input::Mic(Some(mut samples)) => {
                let device = self.device.as_ref().unwrap();
                if !device.shared.stop.load(Acquire) {
                    if device.shared.muted.load(Acquire) {
                        samples.fill(0.);
                    }
                    tx.audio(&samples).await?;
                }
            }
            Input::Mic(None) | Input::Update(None) => {
                return Err(io::Error::other("audio device stopped").into());
            }
            Input::Update(Some(Update::Failed(message))) => {
                return Err(io::Error::other(message).into());
            }
            Input::Update(Some(update)) => {
                let device = self.device.as_mut().unwrap();
                let counters = device.counters();
                match update {
                    Update::Started(id, ms) if device.shared.current(id) => {
                        if let Some(t) = &mut device.timing {
                            t.started(id, ms);
                        }
                        let _ = events.send(Ok(AssistantEvent::PlaybackStarted { id }));
                    }
                    Update::Played(id, segment) if device.shared.current(id) => {
                        tx.send(&Command::Played { id, segment }).await?;
                        if let Some(t) = &mut device.timing {
                            t.played(id, segment);
                        }
                    }
                    Update::Finished(id) if device.shared.current(id) => {
                        if let Some(t) = &mut device.timing {
                            timing(events, t.finished(id, counters));
                        }
                        let _ = events.send(Ok(AssistantEvent::PlaybackFinished { id }));
                    }
                    _ => (),
                }
            }
        }
        Ok(())
    }

    pub(super) fn attached(&self) -> bool {
        self.device
            .as_ref()
            .is_some_and(|d| !d.shared.stop.load(Acquire))
    }

    pub(super) fn observe(
        &mut self,
        event: &Event,
        events: &broadcast::Sender<Observation>,
    ) -> Result<()> {
        let Some(device) = &mut self.device else {
            return Ok(());
        };
        let counters = device.counters();
        if let Some(t) = &mut device.timing {
            timing(events, t.control(event, counters));
        }
        match *event {
            Event::ResponseStarted { id } | Event::VerbatimStarted { id } => {
                device.shared.generation.store(id, Release)
            }
            Event::SpeechStarted => device.shared.generation.store(0, Release),
            Event::Interrupted { id } if device.shared.current(id) => {
                device.shared.generation.store(0, Release)
            }
            Event::SegmentEnd { id, segment } if device.shared.current(id) => device
                .output
                .try_send(Item::Marker(id, segment))
                .map_err(|_| io::Error::other("audio marker queue unavailable"))?,
            Event::Done { id } if device.shared.current(id) => device
                .output
                .try_send(Item::End(id))
                .map_err(|_| io::Error::other("audio completion queue unavailable"))?,
            _ => (),
        }
        Ok(())
    }
    pub(super) fn audio(&mut self, id: u64, samples: Vec<f32>) -> bool {
        let Some(device) = &mut self.device else {
            return false;
        };
        if !device.shared.current(id) {
            return false;
        }
        let at = Instant::now();
        let count = samples.len();
        if device
            .output
            .try_send(Item::Audio(id, samples, at))
            .is_err()
        {
            if let Some(t) = &mut device.timing {
                t.dropped(id, count as u64);
            }
            device.shared.generation.store(0, Release);
            return true;
        }
        if let Some(t) = &mut device.timing {
            t.audio(id, at);
        }
        false
    }
}

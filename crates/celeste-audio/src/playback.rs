use super::*;

// About 10 ms per block at 48 kHz. Tag blocks, not individual samples, so the
// callback can discard a cancelled turn without closing the echo reference.
const BLOCK: usize = 480;
struct Block {
    turn: u64,
    len: usize,
    /// Zero for an audio block; otherwise the ticket for a zero-length segment marker.
    ticket: u64,
    /// Zero-length end-of-response sentinel; clears playback expectation.
    end: bool,
    samples: [f32; BLOCK],
}

pub struct Playback {
    pub(super) active: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    rate: i32,
    output_rate: u32,
    producer: Producer<Block>,
    resampler: Option<Resampler>,
    turn: Option<u64>,
    generation: Arc<AtomicU64>,
    started: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    expecting: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
    underrun_frames: Arc<AtomicU64>,
    level: Arc<AtomicU32>,
    next_ticket: u64,
    errors: ErrorSlot,
}

/// Real-time renderer for queued playback blocks.
///
/// Device callbacks drive it via [`Renderer::render`]; hardware-free tests can
/// obtain one from [`Playback::open`].
pub struct Renderer {
    consumer: Consumer<Block>,
    offset: usize,
    generation: Arc<AtomicU64>,
    started: Arc<AtomicU64>,
    completed: Arc<AtomicU64>,
    expecting: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
    underrun_frames: Arc<AtomicU64>,
    underrunning: bool,
    level: Arc<AtomicU32>,
    pub(super) active: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl Renderer {
    /// Render queued audio into interleaved `data` with `channels` channels,
    /// zero-filling any remainder. Runs on the realtime callback path.
    pub fn render<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T], channels: usize) {
        let channels = channels.max(1);
        if self.paused.load(Ordering::Acquire) {
            // Cancellation still takes effect while paused, but the current
            // turn's audio, markers and underrun accounting stay untouched.
            self.discard_stale();
            data.fill(T::from_sample(0.0));
            self.active.store(false, Ordering::Relaxed);
            self.level.store(0, Ordering::Release);
            return;
        }
        let mut written = 0;
        let mut energy = 0.0f32;
        while let Ok(block) = self.consumer.peek() {
            if self.generation.load(Ordering::Acquire) != block.turn {
                self.offset = 0;
                let _ = self.consumer.pop();
                continue;
            }
            if block.ticket != 0 {
                // The marker follows every audio block for its segment, so the
                // callback has now consumed the segment once it reaches here.
                self.offset = 0;
                self.completed.fetch_max(block.ticket, Ordering::Release);
                let _ = self.consumer.pop();
                continue;
            }
            if block.end {
                self.offset = 0;
                if self.expecting.load(Ordering::Acquire) == block.turn {
                    self.expecting.store(0, Ordering::Release);
                }
                let _ = self.consumer.pop();
                continue;
            }
            if written == data.len() {
                break;
            }
            let n = (block.len - self.offset).min((data.len() - written) / channels);
            if n == 0 {
                break;
            }
            let end = written + n * channels;
            for (frame, &sample) in data[written..end]
                .chunks_exact_mut(channels)
                .zip(&block.samples[self.offset..])
            {
                let clamped = clamp_sample(sample);
                energy += clamped * clamped;
                frame.fill(T::from_sample(clamped));
            }
            self.started.store(block.turn, Ordering::Release);
            written = end;
            self.offset += n;
            if self.offset == block.len {
                self.offset = 0;
                let _ = self.consumer.pop();
            }
        }
        data[written..].fill(T::from_sample(0.0));
        let generation = self.generation.load(Ordering::Acquire);
        let expecting = generation != 0
            && self.expecting.load(Ordering::Acquire) == generation
            && self.started.load(Ordering::Acquire) == generation;
        let starved_frames = ((data.len() - written) / channels) as u64;
        if expecting && starved_frames > 0 {
            if !self.underrunning {
                self.underrunning = true;
                self.underruns.fetch_add(1, Ordering::Relaxed);
            }
            self.underrun_frames
                .fetch_add(starved_frames, Ordering::Relaxed);
        } else {
            self.underrunning = false;
        }
        self.active.store(written > 0, Ordering::Relaxed);
        let frames = written / channels;
        let level = if frames == 0 { 0.0 } else { (energy / frames as f32).sqrt() };
        self.level.store(level.to_bits(), Ordering::Release);
    }

    /// Drop queued blocks from superseded generations without touching the
    /// active turn's audio or completion markers.
    fn discard_stale(&mut self) {
        while let Ok(block) = self.consumer.peek() {
            if self.generation.load(Ordering::Acquire) != block.turn {
                self.offset = 0;
                let _ = self.consumer.pop();
            } else {
                break;
            }
        }
    }
}

impl Playback {
    /// Open a playback queue and renderer without touching audio hardware.
    ///
    /// `output_rate` is the device rate the renderer emits at. Drive the
    /// returned [`Renderer`] with [`Renderer::render`] to consume queued audio.
    pub fn open(
        rate: i32,
        output_rate: u32,
        generation: Arc<AtomicU64>,
    ) -> Result<(Self, Renderer)> {
        Self::pair(rate, output_rate, generation, ErrorSlot::default())
    }

    pub(super) fn pair(
        rate: i32,
        out_rate: u32,
        generation: Arc<AtomicU64>,
        errors: ErrorSlot,
    ) -> Result<(Self, Renderer)> {
        anyhow::ensure!(rate > 0 && out_rate > 0, "invalid audio rate");
        let resampler = if rate as u32 == out_rate {
            None
        } else {
            Some(Resampler::new(rate as u32, out_rate).context("creating playback resampler")?)
        };
        let (producer, consumer) = RingBuffer::new((out_rate as usize * 8).div_ceil(BLOCK));
        let started = Arc::new(AtomicU64::new(0));
        let completed = Arc::new(AtomicU64::new(0));
        let expecting = Arc::new(AtomicU64::new(0));
        let underruns = Arc::new(AtomicU64::new(0));
        let underrun_frames = Arc::new(AtomicU64::new(0));
        let level = Arc::new(AtomicU32::new(0));
        let paused = Arc::new(AtomicBool::new(false));
        let renderer = Renderer {
            consumer,
            offset: 0,
            generation: generation.clone(),
            started: started.clone(),
            completed: completed.clone(),
            expecting: expecting.clone(),
            underruns: underruns.clone(),
            underrun_frames: underrun_frames.clone(),
            underrunning: false,
            level: level.clone(),
            active: Arc::default(),
            paused: paused.clone(),
        };
        Ok((
            Self {
                active: renderer.active.clone(),
                paused,
                rate,
                output_rate: out_rate,
                producer,
                resampler,
                turn: None,
                generation,
                started,
                completed,
                expecting,
                underruns,
                underrun_frames,
                level,
                next_ticket: 1,
                errors,
            },
            renderer,
        ))
    }

    pub fn raw(rate: i32, generation: Arc<AtomicU64>) -> Result<(Self, Stream)> {
        let device = cpal::default_host()
            .default_output_device()
            .context("no default audio output device")?;
        let supported = device
            .default_output_config()
            .context("querying audio output config")?;
        let config = supported.config();
        let errors = ErrorSlot::default();
        let (playback, renderer) =
            Self::pair(rate, config.sample_rate, generation, errors.clone())?;
        let stream = dispatch_build!(
            supported.sample_format(),
            build_output,
            &device,
            &config,
            renderer,
            errors
        )?;
        stream.play().context("starting output stream")?;
        Ok((playback, stream))
    }

    pub fn enqueue(&mut self, id: u64, samples: &[f32]) -> Result<()> {
        let duration = Duration::from_secs_f64(samples.len() as f64 / self.rate as f64);
        let deadline = Instant::now() + duration + Duration::from_secs(10);
        self.check(id)?;
        if samples.is_empty() {
            return Ok(());
        }
        let resampled;
        let same_turn = self.turn == Some(id);
        let samples = if let Some(resampler) = &mut self.resampler {
            if !same_turn {
                resampler.reset();
            }
            resampled = resampler.process(samples);
            &resampled[..]
        } else {
            samples
        };
        self.turn = Some(id);
        self.expecting.store(id, Ordering::Release);
        self.enqueue_blocks(id, samples, deadline)
    }

    fn enqueue_blocks(&mut self, id: u64, samples: &[f32], deadline: Instant) -> Result<()> {
        for part in samples.chunks(BLOCK) {
            while self.producer.is_full() {
                self.check(id)?;
                anyhow::ensure!(Instant::now() < deadline, "audio playback timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
            if self.generation.load(Ordering::Acquire) != id {
                bail!("playback interrupted");
            }
            let mut block = Block {
                turn: id,
                len: part.len(),
                ticket: 0,
                end: false,
                samples: [0.; BLOCK],
            };
            block.samples[..part.len()].copy_from_slice(part);
            self.producer
                .push(block)
                .map_err(|_| anyhow!("playback queue full"))?;
        }
        Ok(())
    }

    /// Shared callback-safe pause flag. While it is true the render callback
    /// fills output with silence without consuming queued audio or markers and
    /// without counting underruns. Blocks from superseded generations are still
    /// discarded while paused.
    pub fn pause_flag(&self) -> Arc<AtomicBool> {
        self.paused.clone()
    }

    /// Flush the resampler tail as audio blocks for `id`.
    ///
    /// Called before a segment marker or finish sentinel so completion is only
    /// confirmed after every sample of the segment has rendered. The resampler
    /// is reset by `flush`, so the next segment starts from a clean boundary
    /// instead of carrying fractional state forward.
    fn flush_resampler(&mut self, id: u64) -> Result<()> {
        if self.turn != Some(id) {
            if let Some(resampler) = &mut self.resampler {
                resampler.reset();
            }
            return Ok(());
        }
        let tail = match &mut self.resampler {
            Some(resampler) => resampler.flush(),
            None => return Ok(()),
        };
        self.enqueue_blocks(id, &tail, Instant::now() + Duration::from_secs(10))
    }

    /// Queue a zero-length marker after all audio already queued for `id`.
    ///
    /// Any resampler tail for the segment is queued first, so the returned
    /// ticket becomes visible through [`Self::completed`] only once the
    /// real-time render callback has consumed every preceding block, the tail,
    /// and the marker itself. Interrupted generations discard the marker
    /// without completing its ticket.
    pub fn enqueue_marker(&mut self, id: u64) -> Result<u64> {
        self.check(id)?;
        self.flush_resampler(id)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.producer.is_full() {
            self.check(id)?;
            anyhow::ensure!(Instant::now() < deadline, "audio playback timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.generation.load(Ordering::Acquire) != id {
            bail!("playback interrupted");
        }
        let ticket = self.next_ticket;
        let next = ticket
            .checked_add(1)
            .context("playback completion ticket overflow")?;
        self.producer
            .push(Block {
                turn: id,
                len: 0,
                ticket,
                end: false,
                samples: [0.; BLOCK],
            })
            .map_err(|_| anyhow!("playback queue full"))?;
        self.next_ticket = next;
        Ok(ticket)
    }

    /// Queue a zero-length end-of-response sentinel after every audio block and
    /// marker already queued for `id`.
    ///
    /// The render callback stops treating silence as an underrun once it
    /// consumes this sentinel. Interrupted turns discard it, and their
    /// underruns are not attributed to the next turn.
    pub fn finish(&mut self, id: u64) -> Result<()> {
        self.check(id)?;
        self.flush_resampler(id)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.producer.is_full() {
            self.check(id)?;
            anyhow::ensure!(Instant::now() < deadline, "audio playback timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.generation.load(Ordering::Acquire) != id {
            bail!("playback interrupted");
        }
        self.turn = Some(id);
        self.producer
            .push(Block {
                turn: id,
                len: 0,
                ticket: 0,
                end: true,
                samples: [0.; BLOCK],
            })
            .map_err(|_| anyhow!("playback queue full"))?;
        Ok(())
    }

    /// Highest completion ticket published by the real-time render callback.
    pub fn completed(&self) -> u64 {
        self.completed.load(Ordering::Acquire)
    }

    /// Latest linear RMS of the samples sent to the render callback.
    pub fn level(&self) -> Arc<AtomicU32> {
        self.level.clone()
    }

    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Shared count of render-callback starvation episodes for the active turn.
    pub fn underruns(&self) -> Arc<AtomicU64> {
        self.underruns.clone()
    }

    /// Shared count of frames the render callback filled with silence while
    /// playback was still expected for the active turn.
    pub fn underrun_frames(&self) -> Arc<AtomicU64> {
        self.underrun_frames.clone()
    }

    fn check(&self, id: u64) -> Result<()> {
        if self.generation.load(Ordering::Acquire) != id {
            bail!("playback interrupted");
        }
        if let Some(err) = take_stream_error(&self.errors) {
            bail!("audio output stream error: {err}");
        }
        Ok(())
    }

    pub fn started(&self, id: u64) -> bool {
        self.started.load(Ordering::Acquire) == id
    }

    pub fn drained(&self) -> Result<bool> {
        if let Some(id) = self.turn {
            self.check(id)?;
        }
        Ok(self.producer.slots() == self.producer.buffer().capacity())
    }
}

fn build_output<T: SizedSample + FromSample<f32> + Send + 'static>(
    device: &Device,
    config: &StreamConfig,
    mut renderer: Renderer,
    errors: ErrorSlot,
) -> Result<Stream> {
    let channels = config.channels.max(1) as usize;
    // The capture loop ignores transient device underruns for stream health; count
    // them here so the demo can report them alongside render-callback
    // starvation without blocking or allocating in the callback.
    let underruns = renderer.underruns.clone();
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data, _: &OutputCallbackInfo| renderer.render(data, channels),
            move |err| {
                if matches!(err, StreamError::BufferUnderrun) {
                    underruns.fetch_add(1, Ordering::Relaxed);
                }
                record_stream_error(&errors, err)
            },
            None,
        )
        .context("building audio output stream")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_keeps_offset_between_callbacks() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        output.enqueue(1, &[0.25, -0.5, 0.75])?;
        let mut data = [1.0f32; 8];
        renderer.render(&mut data[..2], 2);
        assert!(output.started(1) && !output.drained()?);
        renderer.render(&mut data[2..], 2);
        assert_eq!(data, [0.25, 0.25, -0.5, -0.5, 0.75, 0.75, 0., 0.]);
        assert!(output.drained()?);
        Ok(())
    }

    #[test]
    fn interruption_skips_partial_and_queued_blocks_but_keeps_next_turn() -> Result<()> {
        let generation = Arc::new(AtomicU64::new(1));
        let (mut output, mut renderer) =
            Playback::pair(48000, 48000, generation.clone(), ErrorSlot::default())?;
        output.enqueue(1, &[0.5; BLOCK * 3])?;
        let mut data = [0.0f32; 4];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 4]);
        generation.store(2, Ordering::Release);
        assert!(output.enqueue(1, &[0.5]).is_err());
        output.enqueue(2, &[0.25])?;
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25, 0., 0., 0.]);
        assert!(output.started(2) && output.drained()?);
        Ok(())
    }

    #[test]
    fn segment_marker_completes_only_after_partial_renders_finish() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        output.enqueue(1, &[0.5; BLOCK + 10])?;
        let mut data = [0.0f32; 100];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 100]);
        let ticket = output.enqueue_marker(1)?;
        assert_eq!(ticket, 1);
        assert_eq!(output.completed(), 0);

        let mut data = [0.0f32; 200];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 200]);
        assert_eq!(output.completed(), 0);
        assert!(!output.drained()?);

        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        let played = BLOCK + 10 - 300;
        assert!(data[..played].iter().all(|&sample| sample == 0.5));
        assert!(data[played..].iter().all(|&sample| sample == 0.0));
        assert_eq!(output.completed(), ticket);
        assert!(output.drained()?);
        Ok(())
    }

    #[test]
    fn segment_markers_complete_in_order_across_exact_fit_callbacks() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        output.enqueue(1, &[0.25; BLOCK])?;
        let first = output.enqueue_marker(1)?;
        output.enqueue(1, &[-0.25; BLOCK * 2])?;
        let second = output.enqueue_marker(1)?;
        assert_eq!((first, second), (1, 2));

        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25; BLOCK]);
        assert_eq!(output.completed(), first);

        let mut data = [0.0f32; BLOCK * 2];
        renderer.render(&mut data, 1);
        assert_eq!(data, [-0.25; BLOCK * 2]);
        assert_eq!(output.completed(), second);
        assert!(output.drained()?);
        Ok(())
    }

    #[test]
    fn interruption_discards_partial_audio_and_markers_without_completing_them() -> Result<()> {
        let generation = Arc::new(AtomicU64::new(1));
        let (mut output, mut renderer) =
            Playback::pair(48000, 48000, generation.clone(), ErrorSlot::default())?;
        output.enqueue(1, &[0.5; BLOCK * 2])?;
        let stale = output.enqueue_marker(1)?;
        let mut data = [0.0f32; 64];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 64]);
        assert_eq!(output.completed(), 0);

        generation.store(2, Ordering::Release);
        assert!(output.enqueue(1, &[0.5]).is_err());
        assert!(output.enqueue_marker(1).is_err());

        let mut data = [0.0f32; 64];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; 64]);
        assert_eq!(output.completed(), 0);
        assert!(!output.started(2));

        output.enqueue(2, &[0.25; BLOCK])?;
        let current = output.enqueue_marker(2)?;
        assert!(current > stale);
        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25; BLOCK]);
        assert_eq!(output.completed(), current);
        assert!(output.started(2) && output.drained()?);
        Ok(())
    }

    #[test]
    fn underrun_counts_starvation_while_turn_is_expected_and_finish_clears_it() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        let underruns = output.underruns();
        let frames = output.underrun_frames();
        let mut data = [1.0f32; BLOCK];

        // Idle silence before a response is not an underrun.
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; BLOCK]);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);

        output.enqueue(1, &[0.5; BLOCK])?;
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; BLOCK]);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);

        // The turn is still expected to deliver more audio, so two starved
        // callbacks form one underrun episode.
        renderer.render(&mut data, 1);
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; BLOCK]);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), (BLOCK * 2) as u64);

        output.finish(1)?;
        renderer.render(&mut data, 1);
        renderer.render(&mut data, 1);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), (BLOCK * 2) as u64);
        Ok(())
    }

    #[test]
    fn finish_sentinel_follows_segment_markers_and_completes_them() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        let underruns = output.underruns();
        output.enqueue(1, &[0.5; BLOCK])?;
        let ticket = output.enqueue_marker(1)?;
        output.finish(1)?;
        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; BLOCK]);
        assert_eq!(output.completed(), ticket);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert!(output.drained()?);
        Ok(())
    }

    #[test]
    fn interrupted_turn_does_not_charge_its_silence_to_the_next_turn() -> Result<()> {
        let generation = Arc::new(AtomicU64::new(1));
        let (mut output, mut renderer) =
            Playback::pair(48000, 48000, generation.clone(), ErrorSlot::default())?;
        let underruns = output.underruns();
        let frames = output.underrun_frames();
        output.enqueue(1, &[0.5; BLOCK])?;
        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; BLOCK]);

        generation.store(2, Ordering::Release);
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; BLOCK]);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);

        output.enqueue(2, &[0.25; BLOCK])?;
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25; BLOCK]);
        renderer.render(&mut data, 1);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), BLOCK as u64);
        Ok(())
    }

    #[test]
    fn pause_zero_fills_without_consuming_audio_markers_or_underruns() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        let underruns = output.underruns();
        let frames = output.underrun_frames();
        let pause = output.pause_flag();
        output.enqueue(1, &[0.5; BLOCK + 10])?;
        let ticket = output.enqueue_marker(1)?;
        output.finish(1)?;

        let mut data = [1.0f32; 100];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 100]);
        assert!(output.started(1) && !output.drained()?);
        assert_eq!(output.completed(), 0);

        pause.store(true, Ordering::Release);
        for _ in 0..3 {
            let mut paused = [1.0f32; 200];
            renderer.render(&mut paused, 1);
            assert_eq!(paused, [0.0; 200]);
        }
        assert_eq!(output.completed(), 0);
        assert!(!output.drained()?);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);

        pause.store(false, Ordering::Release);
        let mut resumed = [0.0f32; 200];
        renderer.render(&mut resumed, 1);
        assert_eq!(resumed, [0.5; 200]);
        assert_eq!(output.completed(), 0);

        let mut tail = [0.0f32; 200];
        renderer.render(&mut tail, 1);
        assert!(tail[..190].iter().all(|&sample| sample == 0.5));
        assert!(tail[190..].iter().all(|&sample| sample == 0.0));
        assert_eq!(output.completed(), ticket);
        assert!(output.drained()?);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn pause_does_not_count_starvation_underruns() -> Result<()> {
        let (mut output, mut renderer) = Playback::pair(
            48000,
            48000,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        let underruns = output.underruns();
        let frames = output.underrun_frames();
        let pause = output.pause_flag();
        let mut data = [1.0f32; BLOCK];

        output.enqueue(1, &[0.5; BLOCK])?;
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; BLOCK]);

        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; BLOCK]);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), BLOCK as u64);

        pause.store(true, Ordering::Release);
        for _ in 0..3 {
            let mut paused = [1.0f32; BLOCK];
            renderer.render(&mut paused, 1);
            assert_eq!(paused, [0.0; BLOCK]);
        }
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), BLOCK as u64);

        pause.store(false, Ordering::Release);
        renderer.render(&mut data, 1);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), (BLOCK * 2) as u64);

        output.finish(1)?;
        renderer.render(&mut data, 1);
        assert_eq!(underruns.load(Ordering::Relaxed), 1);
        assert_eq!(frames.load(Ordering::Relaxed), (BLOCK * 2) as u64);
        Ok(())
    }

    #[test]
    fn paused_cancellation_discards_stale_blocks_without_consuming_next_turn() -> Result<()> {
        let generation = Arc::new(AtomicU64::new(1));
        let (mut output, mut renderer) =
            Playback::pair(48000, 48000, generation.clone(), ErrorSlot::default())?;
        let underruns = output.underruns();
        let frames = output.underrun_frames();
        let pause = output.pause_flag();

        output.enqueue(1, &[0.5; BLOCK * 2])?;
        let stale = output.enqueue_marker(1)?;
        let mut data = [0.0f32; 64];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.5; 64]);

        pause.store(true, Ordering::Release);
        generation.store(2, Ordering::Release);
        let mut data = [1.0f32; 64];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.0; 64]);
        assert_eq!(output.completed(), 0);
        assert!(!output.started(2));
        assert_eq!(
            output.producer.slots(),
            output.producer.buffer().capacity(),
            "stale blocks should be discarded while paused"
        );
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);

        output.enqueue(2, &[0.25; BLOCK])?;
        let ticket = output.enqueue_marker(2)?;
        assert!(ticket > stale);
        let mut paused = [1.0f32; 64];
        renderer.render(&mut paused, 1);
        assert_eq!(paused, [0.0; 64]);
        assert!(!output.started(2));
        assert!(!output.drained()?);
        assert_eq!(output.completed(), 0);

        pause.store(false, Ordering::Release);
        let mut data = [0.0f32; BLOCK];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25; BLOCK]);
        assert_eq!(output.completed(), ticket);
        assert!(output.started(2) && output.drained()?);
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert_eq!(frames.load(Ordering::Relaxed), 0);
        Ok(())
    }

    fn expected_outputs(samples: usize, input_rate: u32, output_rate: u32) -> usize {
        let numerator = samples as u128 * output_rate as u128;
        numerator.div_ceil(input_rate as u128) as usize
    }

    fn render_until_drained(renderer: &mut Renderer, output: &Playback) -> Result<usize> {
        let mut rendered = 0;
        loop {
            let mut data = [0.0f32; 1];
            renderer.render(&mut data, 1);
            rendered += 1;
            if output.drained()? {
                return Ok(rendered);
            }
        }
    }

    #[test]
    fn markers_flush_resampler_tail_before_completion_without_drift() -> Result<()> {
        let input_rate = 44_100u32;
        let output_rate = 48_000u32;
        let (mut output, mut renderer) = Playback::pair(
            input_rate as i32,
            output_rate,
            Arc::new(AtomicU64::new(1)),
            ErrorSlot::default(),
        )?;
        let underruns = output.underruns();

        for (segment, samples) in [1000usize, 2000].into_iter().enumerate() {
            let expected = expected_outputs(samples, input_rate, output_rate);
            output.enqueue(1, &vec![0.5; samples])?;
            let produced = render_until_drained(&mut renderer, &output)?;
            assert!(produced < expected, "lookahead should remain buffered");
            assert_eq!(output.completed(), segment as u64);

            let ticket = output.enqueue_marker(1)?;
            assert_eq!(ticket, segment as u64 + 1);
            assert_eq!(output.completed(), segment as u64);

            let mut tail = 0;
            loop {
                let mut data = [0.0f32; 1];
                renderer.render(&mut data, 1);
                tail += 1;
                if output.drained()? {
                    assert_eq!(output.completed(), ticket);
                    break;
                }
                assert_eq!(output.completed(), segment as u64);
            }
            assert!(tail > 0, "marker must follow the flushed tail");
            assert_eq!(produced + tail, expected);
        }
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn open_creates_hardware_free_pair() -> Result<()> {
        let (mut output, mut renderer) = Playback::open(48000, 48000, Arc::new(AtomicU64::new(1)))?;
        output.enqueue(1, &[0.25; 4])?;
        let mut data = [0.0f32; 4];
        renderer.render(&mut data, 1);
        assert_eq!(data, [0.25; 4]);
        assert!(output.started(1) && output.drained()?);
        Ok(())
    }
}

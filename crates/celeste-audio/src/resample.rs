//! Streaming band-limited sample-rate conversion.
//!
//! [`Resampler`] is a causal, linear-phase FIR interpolator. Each output sample
//! `m` represents input time `m * input_rate / output_rate` (zero-padded before
//! the first and after the last input sample). The filter is a precomputed
//! Blackman-Harris windowed sinc, evaluated at 256 fractional phases with
//! linear interpolation between rows. Timing is tracked with an exact integer
//! phase accumulator, so the number of output samples for `N` input samples is
//! always `ceil(N * output_rate / input_rate)` after `process` followed by
//! `flush`, regardless of how the input is split into frames. `flush`
//! zero-pads the tail, returns the remaining samples, and resets stream state
//! so the same instance can be reused for the next stream.
//!
//! Streaming latency is `taps / 2` input samples: 64 input samples when
//! upsampling (about 1.5 ms at 44.1 kHz or 4 ms at 16 kHz) and 128 input
//! samples when downsampling (about 2.7-2.9 ms at 44.1/48 kHz). Memory is
//! bounded per instance: the phase table is at most 257 * 256 `f32` values and
//! the history ring is 512 `f32` values, independent of the rate ratio.
//!
//! Equal input and output rates take an exact, zero-delay pass-through path.

/// Number of fractional-phase intervals in the interpolation table.
const PHASES: usize = 256;

/// Filter length used when output_rate > input_rate.
///
/// The wider input Nyquist band needs less transition sharpness, so a shorter
/// filter keeps latency down while still reaching the input Nyquist guard.
const UPSAMPLE_TAPS: usize = 128;

/// Filter length used when output_rate < input_rate.
///
/// Downsampling puts the stopband edge at the output Nyquist frequency. The
/// longer filter keeps the passband flat up to ~90% of the output Nyquist and
/// still rejects aliases just above it.
const DOWNSAMPLE_TAPS: usize = 256;

/// Power-of-two ring capacity. The largest filter needs 256 retained samples;
/// the extra room keeps the wrap arithmetic branch-free and makes overflow
/// impossible under the pruning invariant.
const RING_SIZE: usize = 512;
const RING_MASK: usize = RING_SIZE - 1;

/// A streaming anti-aliased sample-rate converter for mono `f32` audio.
pub(super) struct Resampler {
    input_rate: u32,
    output_rate: u32,
    /// Integer part of `input_rate / output_rate` input samples per output.
    step_whole: u64,
    /// Remainder numerator of `input_rate / output_rate`, in units of 1/output_rate.
    step_frac: u64,
    passthrough: bool,
    taps: usize,
    half: usize,
    /// `(PHASES + 1) * taps` normalized windowed-sinc coefficients, row-major.
    table: Vec<f32>,
    /// Recent input samples. The sample at absolute index `first_index + i`
    /// lives at `buf[(head + i) & RING_MASK]`.
    buf: [f32; RING_SIZE],
    head: usize,
    len: usize,
    first_index: u64,
    /// Number of input samples received since the last reset/flush.
    total_in: u64,
    /// Floor of the input time of the next output sample.
    next_base: u64,
    /// Fractional part of the next output time, numerator over `output_rate`.
    phase: u64,
    /// Number of outputs emitted for the current stream.
    emitted: u64,
}

impl Resampler {
    /// Creates a resampler for `input_rate` -> `output_rate`.
    ///
    /// Returns `None` for a zero rate. Equal rates are accepted and use an
    /// exact pass-through.
    pub(super) fn new(input_rate: u32, output_rate: u32) -> Option<Self> {
        if input_rate == 0 || output_rate == 0 {
            return None;
        }

        let passthrough = input_rate == output_rate;
        let (taps, half, table) = if passthrough {
            (0, 0, Vec::new())
        } else {
            let taps = if output_rate < input_rate {
                DOWNSAMPLE_TAPS
            } else {
                UPSAMPLE_TAPS
            };
            let half = taps / 2;
            // Blackman-Harris-4 transition width is approximately 8 bins in
            // Nyquist-normalized frequency. Placing the cutoff half a
            // transition below the limiting Nyquist puts the stopband edge at
            // that Nyquist while keeping the passband flat to ~90% of it.
            let transition = 8.0 / taps as f64;
            let limiting_nyquist = (output_rate as f64 / input_rate as f64).min(1.0);
            let cutoff = (limiting_nyquist - 0.5 * transition).max(limiting_nyquist * 0.8);
            (taps, half, build_filter(taps, cutoff))
        };

        let input = input_rate as u64;
        let output = output_rate as u64;
        Some(Self {
            input_rate,
            output_rate,
            step_whole: input / output,
            step_frac: input % output,
            passthrough,
            taps,
            half,
            table,
            buf: [0.0; RING_SIZE],
            head: 0,
            len: 0,
            first_index: 0,
            total_in: 0,
            next_base: 0,
            phase: 0,
            emitted: 0,
        })
    }

    /// Feeds one arbitrary-sized input frame and returns all output samples
    /// that are ready with the current lookahead.
    ///
    /// No per-sample heap allocation occurs; the returned vector is allocated
    /// once per call with the exact number of samples this call can emit.
    /// Samples still inside the lookahead window are emitted by [`flush`].
    pub(super) fn process(&mut self, samples: &[f32]) -> Vec<f32> {
        if self.passthrough {
            return samples.to_vec();
        }

        let available = self
            .total_in
            .saturating_add(samples.len() as u64)
            .saturating_sub(self.half as u64);
        let eligible = self.output_count(available);
        let capacity = eligible
            .saturating_sub(self.emitted as u128)
            .min(isize::MAX as u128) as usize;
        let mut output = Vec::with_capacity(capacity);

        for &sample in samples {
            self.push_sample(sample);
            self.emit_ready(&mut output);
            self.prune();
        }

        output
    }

    /// Clears all stream state and pending samples, retaining the filter table
    /// for reuse on a new stream.
    pub(super) fn reset(&mut self) {
        self.head = 0;
        self.len = 0;
        self.first_index = 0;
        self.total_in = 0;
        self.next_base = 0;
        self.phase = 0;
        self.emitted = 0;
    }

    /// Drains the remaining samples of a finite stream using zero lookahead,
    /// then resets the resampler for a new stream.
    ///
    /// If `N` input samples were supplied since the last reset/flush, the total
    /// number of samples returned by `process` plus `flush` is exactly
    /// `ceil(N * output_rate / input_rate)`. Calling `flush` again without new
    /// input returns an empty vector.
    pub(super) fn flush(&mut self) -> Vec<f32> {
        if self.passthrough {
            return Vec::new();
        }

        let total = self.output_count(self.total_in);
        let capacity = total
            .saturating_sub(self.emitted as u128)
            .min(isize::MAX as u128) as usize;
        let mut output = Vec::with_capacity(capacity);

        while self.next_base < self.total_in {
            let sample = self.compute_output();
            output.push(sample);
            self.advance();
            self.emitted += 1;
        }

        self.reset();
        output
    }

    /// Number of output samples for a finite input duration, as an exact
    /// integer ceiling of `input_samples * output_rate / input_rate`.
    fn output_count(&self, input_samples: u64) -> u128 {
        let numerator = input_samples as u128 * self.output_rate as u128;
        let denominator = self.input_rate as u128;
        numerator.div_ceil(denominator)
    }

    fn push_sample(&mut self, sample: f32) {
        if self.len == RING_SIZE {
            // Defensive only: pruning keeps at most `taps` samples alive.
            self.head = (self.head + 1) & RING_MASK;
            self.len -= 1;
            self.first_index += 1;
        }
        let tail = (self.head + self.len) & RING_MASK;
        self.buf[tail] = sample;
        self.len += 1;
        self.total_in += 1;
    }

    /// Emits every output whose full filter support (including future input)
    /// has arrived.
    fn emit_ready(&mut self, output: &mut Vec<f32>) {
        let half = self.half as u64;
        while self.next_base.saturating_add(half) < self.total_in {
            let sample = self.compute_output();
            output.push(sample);
            self.advance();
            self.emitted += 1;
        }
    }

    /// Advances the exact rational output time by `input_rate / output_rate`.
    fn advance(&mut self) {
        self.phase += self.step_frac;
        self.next_base = self.next_base.saturating_add(self.step_whole);
        if self.phase >= self.output_rate as u64 {
            self.phase -= self.output_rate as u64;
            self.next_base = self.next_base.saturating_add(1);
        }
    }

    /// Drops history that cannot be touched by the next or any later output.
    fn prune(&mut self) {
        let earliest = self
            .next_base
            .saturating_sub(self.half as u64 - 1)
            .min(self.total_in);
        let drop = earliest
            .saturating_sub(self.first_index)
            .min(self.len as u64) as usize;
        if drop != 0 {
            self.head = (self.head + drop) & RING_MASK;
            self.len -= drop;
            self.first_index += drop as u64;
        }
    }

    /// Computes one output sample at `(next_base, phase)`.
    ///
    /// Indices before zero or after the last received sample read as zero.
    /// During `process`, `emit_ready` guarantees that the future side is
    /// present, so the fast path handles the steady-state majority.
    fn compute_output(&self) -> f32 {
        let output_rate = self.output_rate as u64;
        let scaled_phase = self.phase * PHASES as u64;
        let row = (scaled_phase / output_rate) as usize;
        let frac = (scaled_phase % output_rate) as f32 / output_rate as f32;

        let row_start = row * self.taps;
        let a = &self.table[row_start..row_start + self.taps];
        let b = &self.table[row_start + self.taps..row_start + 2 * self.taps];

        let base = self.next_base;
        let half = self.half as u64;
        let total = self.total_in;
        let first_needed = base.saturating_sub(half - 1);
        let last_needed = base.saturating_add(half);

        let steady = base >= half - 1 && last_needed < total && first_needed >= self.first_index;

        if steady {
            let mut ring = (self.head + (first_needed - self.first_index) as usize) & RING_MASK;
            let mut acc = 0.0f32;
            for k in 0..self.taps {
                let weight = a[k] + (b[k] - a[k]) * frac;
                acc += self.buf[ring] * weight;
                ring = (ring + 1) & RING_MASK;
            }
            acc
        } else {
            // Startup, flush, and the rare case where an output falls beyond
            // the currently received input. Zero-fill out-of-range taps.
            let first = self.first_index as i128;
            let end = total as i128;
            let start = base as i128 - (half as i128 - 1);
            let mut acc = 0.0f32;
            for k in 0..self.taps {
                let index = start + k as i128;
                let sample = if index >= first && index < end {
                    let offset = (index - first) as usize;
                    if offset < self.len {
                        self.buf[(self.head + offset) & RING_MASK]
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                let weight = a[k] + (b[k] - a[k]) * frac;
                acc += sample * weight;
            }
            acc
        }
    }
}

/// Builds the normalized fractional-phase windowed-sinc table.
///
/// Row `p` is the kernel at fractional phase `p / PHASES`. Tap `k` corresponds
/// to offset `j = k - (half - 1)` in `[-half + 1, half]`. A 4-term
/// Blackman-Harris window (`-92 dB` sidelobes) keeps the stopband clean while
/// the linear interpolation between adjacent rows supplies any rational phase.
fn build_filter(taps: usize, cutoff: f64) -> Vec<f32> {
    const A0: f64 = 0.35875;
    const A1: f64 = 0.48829;
    const A2: f64 = 0.14128;
    const A3: f64 = 0.01168;

    let half = (taps / 2) as f64;
    let mut table = vec![0.0f32; (PHASES + 1) * taps];

    for phase_index in 0..=PHASES {
        let phase = phase_index as f64 / PHASES as f64;
        let row = &mut table[phase_index * taps..(phase_index + 1) * taps];
        let mut sum = 0.0f64;

        for (k, slot) in row.iter_mut().enumerate() {
            let offset = k as f64 - (half - 1.0);
            let distance = phase - offset;
            let x = distance / half;

            let window = if x.abs() >= 1.0 {
                0.0
            } else {
                let c1 = (std::f64::consts::PI * x).cos();
                let c2 = 2.0 * c1 * c1 - 1.0;
                let c3 = 4.0 * c1 * c1 * c1 - 3.0 * c1;
                A0 + A1 * c1 + A2 * c2 + A3 * c3
            };

            let arg = std::f64::consts::PI * cutoff * distance;
            let sinc = if arg == 0.0 { 1.0 } else { arg.sin() / arg };
            let value = cutoff * sinc * window;
            *slot = value as f32;
            sum += value;
        }

        // Exact unity DC gain at every fractional phase removes truncation
        // ripple without affecting the filter's zero locations.
        let inv_sum = 1.0 / sum;
        for slot in row.iter_mut() {
            *slot = (*slot as f64 * inv_sum) as f32;
        }
    }

    table
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE_PAIRS: &[(u32, u32)] = &[
        (48_000, 16_000),
        (44_100, 16_000),
        (16_000, 48_000),
        (44_100, 48_000),
        (48_000, 44_100),
        (8_000, 48_000),
        (48_000, 8_000),
        (22_050, 44_100),
        (48_000, 48_000),
    ];

    fn expected_outputs(input_samples: usize, input_rate: u32, output_rate: u32) -> usize {
        let numerator = input_samples as u128 * output_rate as u128;
        numerator.div_ceil(input_rate as u128) as usize
    }

    fn run_stream(resampler: &mut Resampler, input: &[f32]) -> Vec<f32> {
        let mut output = resampler.process(input);
        output.extend(resampler.flush());
        output
    }

    fn sine_wave(rate: u32, frequency: f64, samples: usize) -> Vec<f32> {
        let step = 2.0 * std::f64::consts::PI * frequency / rate as f64;
        (0..samples)
            .map(|n| (step * n as f64).sin() as f32)
            .collect()
    }

    fn rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        (samples
            .iter()
            .map(|&sample| f64::from(sample) * f64::from(sample))
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt()
    }

    fn ratio_db(ratio: f64) -> f64 {
        20.0 * ratio.max(1e-30).log10()
    }

    /// Magnitude of a single frequency bin over `samples`, whose local index
    /// starts at zero. Frequencies with an integer number of cycles over the
    /// slice are orthogonal, so no window is needed.
    fn tone_amplitude(samples: &[f32], rate: u32, frequency: f64) -> f64 {
        let step = 2.0 * std::f64::consts::PI * frequency / rate as f64;
        let mut real = 0.0f64;
        let mut imag = 0.0f64;
        for (n, &sample) in samples.iter().enumerate() {
            let phase = step * n as f64;
            let sample = f64::from(sample);
            real += sample * phase.cos();
            imag -= sample * phase.sin();
        }
        2.0 * (real * real + imag * imag).sqrt() / samples.len() as f64
    }

    #[test]
    fn invalid_rates_are_rejected() {
        assert!(Resampler::new(0, 48_000).is_none());
        assert!(Resampler::new(48_000, 0).is_none());
        assert!(Resampler::new(0, 0).is_none());
        assert!(Resampler::new(48_000, 48_000).is_some());
    }

    #[test]
    fn equal_rates_are_exact_passthrough() {
        for rate in [16_000, 44_100, 48_000] {
            let input: Vec<f32> = (0..1000)
                .map(|i| ((i * 37 % 1009) as f32 / 504.5) - 1.0)
                .collect();
            let mut resampler = Resampler::new(rate, rate).unwrap();
            let mut output = Vec::new();
            for chunk in input.chunks(73) {
                output.extend(resampler.process(chunk));
            }
            assert_eq!(output, input);
            assert!(resampler.flush().is_empty());
            assert!(resampler.flush().is_empty());
        }
    }

    #[test]
    fn alias_attenuation_on_downsampling() {
        // All tones are below the input Nyquist but above the output Nyquist,
        // so an unfiltered converter would fold them into the output band.
        let cases = [
            (48_000, 16_000, 10_000.0),
            (48_000, 16_000, 23_000.0),
            (44_100, 16_000, 10_000.0),
            (48_000, 44_100, 23_000.0),
            (44_100, 22_050, 20_000.0),
        ];
        for (input_rate, output_rate, frequency) in cases {
            let samples = input_rate as usize;
            let input = sine_wave(input_rate, frequency, samples);
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            let output = run_stream(&mut resampler, &input);
            assert_eq!(
                output.len(),
                expected_outputs(samples, input_rate, output_rate)
            );

            let skip = (output.len() / 10).max(256);
            let attenuation = ratio_db(rms(&output[skip..output.len() - skip]) / rms(&input));
            assert!(
                attenuation < -80.0,
                "{input_rate}->{output_rate} leaked a {frequency} Hz alias at {attenuation:.1} dB"
            );
        }
    }

    #[test]
    fn image_attenuation_on_upsampling() {
        // A 3 kHz tone at 16 kHz has interpolation images at 13 kHz and
        // 19 kHz when converted to 48 kHz. They must be removed by the
        // reconstruction filter, while the 3 kHz fundamental passes at unity.
        let (input_rate, output_rate) = (16_000u32, 48_000u32);
        let samples = input_rate as usize;
        let input = sine_wave(input_rate, 3_000.0, samples);
        let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
        let output = run_stream(&mut resampler, &input);
        assert_eq!(output.len(), 48_000);

        let skip = 4_800;
        let measured = &output[skip..skip + 24_000];
        let fundamental = tone_amplitude(measured, output_rate, 3_000.0);
        assert!(
            (fundamental - 1.0).abs() < 1e-3,
            "fundamental amplitude {fundamental}"
        );
        for image in [13_000.0, 19_000.0] {
            let level = ratio_db(tone_amplitude(measured, output_rate, image) / fundamental);
            assert!(
                level < -80.0,
                "16k->48k left a {image} Hz image at {level:.1} dB"
            );
        }
    }

    #[test]
    fn passband_is_flat() {
        let cases = [
            (48_000, 16_000, 1_000.0),
            (48_000, 16_000, 6_000.0),
            (44_100, 16_000, 6_000.0),
            (16_000, 48_000, 1_000.0),
            (16_000, 48_000, 6_000.0),
            (44_100, 48_000, 1_000.0),
            (44_100, 48_000, 18_000.0),
            (48_000, 44_100, 1_000.0),
            (48_000, 44_100, 20_000.0),
        ];
        for (input_rate, output_rate, frequency) in cases {
            let samples = input_rate as usize;
            let input = sine_wave(input_rate, frequency, samples);
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            let output = run_stream(&mut resampler, &input);
            assert_eq!(
                output.len(),
                expected_outputs(samples, input_rate, output_rate)
            );

            let skip = (output.len() / 10).max(512);
            let gain = rms(&output[skip..output.len() - skip]) / rms(&input);
            let gain_db = ratio_db(gain);
            assert!(
                gain_db.abs() < 0.2,
                "{input_rate}->{output_rate} at {frequency} Hz has {gain_db:.2} dB passband gain"
            );
        }
    }

    #[test]
    fn dc_gain_is_unity() {
        for &(input_rate, output_rate) in RATE_PAIRS {
            let samples = input_rate as usize;
            let input = vec![0.75f32; samples];
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            let output = run_stream(&mut resampler, &input);
            assert_eq!(
                output.len(),
                expected_outputs(samples, input_rate, output_rate)
            );
            let skip = (output.len() / 10).max(512);
            let measured = &output[skip..output.len() - skip];
            let mean = measured.iter().map(|&s| f64::from(s)).sum::<f64>() / measured.len() as f64;
            assert!(
                (mean - 0.75).abs() < 1e-3,
                "{input_rate}->{output_rate} DC mean {mean}"
            );
        }
    }

    #[test]
    fn arbitrary_split_is_bit_exact() {
        let samples = 4096usize;
        let input: Vec<f32> = (0..samples)
            .map(|i| {
                let x = i as f32;
                (x * 0.017).sin() * 0.7 + (x * 0.111).cos() * 0.2
            })
            .collect();
        let pattern = [
            0usize, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987,
        ];

        for &(input_rate, output_rate) in RATE_PAIRS {
            let mut whole = Resampler::new(input_rate, output_rate).unwrap();
            let expected = run_stream(&mut whole, &input);
            assert_eq!(
                expected.len(),
                expected_outputs(samples, input_rate, output_rate),
                "{input_rate}->{output_rate} whole-stream count"
            );

            let mut split = Resampler::new(input_rate, output_rate).unwrap();
            let mut output = Vec::new();
            let mut position = 0usize;
            let mut step = 0usize;
            while position < samples {
                let take = pattern[step % pattern.len()].min(samples - position);
                output.extend(split.process(&input[position..position + take]));
                position += take;
                step += 1;
            }
            output.extend(split.flush());

            assert_eq!(
                output.len(),
                expected.len(),
                "{input_rate}->{output_rate} split count"
            );
            assert!(
                output
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{input_rate}->{output_rate} split output differs from one-shot output"
            );
            assert!(split.flush().is_empty());
            assert!(split.process(&[]).is_empty());
        }
    }

    #[test]
    fn output_count_is_exact_for_all_frame_sizes() {
        let lengths = [
            0usize, 1, 2, 3, 4, 5, 7, 16, 63, 64, 65, 127, 128, 129, 255, 256, 257, 511, 512, 1000,
            4096,
        ];
        for &(input_rate, output_rate) in RATE_PAIRS {
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            for &length in &lengths {
                resampler.reset();
                let input: Vec<f32> = (0..length).map(|i| (i as f32 * 0.013).sin()).collect();
                let mut total = resampler.process(&input).len();
                total += resampler.flush().len();
                assert_eq!(
                    total,
                    expected_outputs(length, input_rate, output_rate),
                    "{input_rate}->{output_rate}, {length} input samples"
                );
                assert!(resampler.flush().is_empty());
            }
        }
    }

    #[test]
    fn reset_and_flush_restart_cleanly() {
        let first: Vec<f32> = (0..3000).map(|i| (i as f32 * 0.031).sin() * 0.5).collect();
        let second: Vec<f32> = (0..2500).map(|i| (i as f32 * 0.071).cos() * 0.4).collect();

        for &(input_rate, output_rate) in &[
            (48_000, 16_000),
            (44_100, 48_000),
            (48_000, 44_100),
            (48_000, 48_000),
        ] {
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            let first_run = run_stream(&mut resampler, &first);

            // flush() resets stream state, so a new stream starts cleanly
            // without an explicit reset().
            let second_run = run_stream(&mut resampler, &second);
            let mut fresh = Resampler::new(input_rate, output_rate).unwrap();
            let expected_second = run_stream(&mut fresh, &second);
            assert_eq!(second_run.len(), expected_second.len());
            assert!(
                second_run
                    .iter()
                    .zip(&expected_second)
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );

            // reset() discards an unfinished stream, including its lookahead.
            let _partial = resampler.process(&first[..first.len() / 2]);
            resampler.reset();
            let after_reset = run_stream(&mut resampler, &second);
            assert_eq!(after_reset.len(), expected_second.len());
            assert!(
                after_reset
                    .iter()
                    .zip(&expected_second)
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );

            // The first stream itself is reproducible after reset.
            resampler.reset();
            let first_again = run_stream(&mut resampler, &first);
            assert_eq!(first_again.len(), first_run.len());
            assert!(
                first_again
                    .iter()
                    .zip(&first_run)
                    .all(|(a, b)| a.to_bits() == b.to_bits())
            );
        }
    }

    #[test]
    fn output_timing_is_phase_aligned() {
        // Output sample m is x(m * input_rate / output_rate); the lookahead is
        // an emission delay, not an index shift in the returned signal.
        let (input_rate, output_rate, frequency) = (48_000u32, 16_000u32, 1_000.0f64);
        let input = sine_wave(input_rate, frequency, input_rate as usize);
        let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
        let output = run_stream(&mut resampler, &input);
        assert_eq!(output.len(), 16_000);
        for (m, &sample) in output.iter().enumerate().take(14_400).skip(1_600) {
            let expected =
                (2.0 * std::f64::consts::PI * frequency * m as f64 / output_rate as f64).sin();
            assert!(
                (f64::from(sample) - expected).abs() < 1e-4,
                "output sample {m} is not aligned with input time"
            );
        }
    }

    #[test]
    fn startup_delay_is_small_and_bounded() {
        // 48k -> 16k: 256-tap filter, 128 input samples of lookahead.
        let mut down = Resampler::new(48_000, 16_000).unwrap();
        assert!(down.process(&vec![0.0; 128]).is_empty());
        assert_eq!(down.process(&[1.0]).len(), 1);

        // 16k -> 48k: 128-tap filter, 64 input samples of lookahead.
        let mut up = Resampler::new(16_000, 48_000).unwrap();
        assert!(up.process(&vec![0.0; 64]).is_empty());
        assert_eq!(up.process(&[1.0]).len(), 3);
    }

    #[test]
    fn uncommon_rates_keep_memory_bounded_and_counts_exact() {
        let cases = [
            (44_101u32, 16_001u32),
            (48_001, 47_999),
            (12_347, 9_999),
            (96_000, 11_025),
            (11_025, 96_000),
            (19_999, 44_101),
            (44_100, 8_000),
            (8_000, 44_100),
        ];
        let chunk_len = 777usize;
        let chunks = 16usize;
        let input: Vec<f32> = (0..chunk_len)
            .map(|i| ((i * 37 % 1000) as f32 / 500.0) - 1.0)
            .collect();

        for (input_rate, output_rate) in cases {
            let mut resampler = Resampler::new(input_rate, output_rate).unwrap();
            assert!(resampler.table.len() <= (PHASES + 1) * DOWNSAMPLE_TAPS);
            assert!(resampler.buf.len() == RING_SIZE);

            let mut total = 0usize;
            for _ in 0..chunks {
                let output = resampler.process(&input);
                total += output.len();
                assert!(resampler.len <= RING_SIZE);
                assert_eq!(
                    resampler.first_index + resampler.len as u64,
                    resampler.total_in
                );
                assert!(output.iter().all(|sample| sample.is_finite()));
            }
            total += resampler.flush().len();
            assert_eq!(
                total,
                expected_outputs(chunk_len * chunks, input_rate, output_rate),
                "{input_rate}->{output_rate} uncommon-rate count"
            );
            assert_eq!(resampler.total_in, 0);
            assert_eq!(resampler.len, 0);
        }
    }

    #[test]
    fn extreme_rate_ratios_are_bounded() {
        // 1 Hz -> 48 kHz: one input sample produces one second of output.
        let mut up = Resampler::new(1, 48_000).unwrap();
        let output = run_stream(&mut up, &[1.0]);
        assert_eq!(output.len(), 48_000);
        assert!(output.iter().all(|sample| sample.is_finite()));
        assert!(up.table.len() <= (PHASES + 1) * UPSAMPLE_TAPS);

        // 48 kHz -> 1 Hz: one second of input produces one output sample.
        let mut down = Resampler::new(48_000, 1).unwrap();
        let input = vec![1.0f32; 48_000];
        let output = run_stream(&mut down, &input);
        assert_eq!(output.len(), 1);
        assert!(output[0].is_finite());
        // The step starts at t=0, so zero-padding the missing past gives half
        // the steady value. A dropped history would instead give zero.
        assert!(output[0] > 0.4 && output[0] < 0.6, "got {}", output[0]);
        assert!(down.table.len() <= (PHASES + 1) * DOWNSAMPLE_TAPS);

        // A large integer decimation factor still retains the right history.
        let mut down = Resampler::new(48_000, 100).unwrap();
        let output = run_stream(&mut down, &vec![1.0f32; 48_000]);
        assert_eq!(output.len(), 100);
        assert!(
            (output[50] - 1.0).abs() < 1e-3,
            "steady DC sample {}",
            output[50]
        );
    }
}

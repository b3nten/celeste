//! Consolidated per-response timing and playback diagnostics for the audio
//! driver.
//!
//! One report is produced per response after playback finishes or the response
//! is interrupted. Keeping the data here also keeps the event association rules
//! (input metrics belong to the next response) testable without audio devices
//! or a server.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    time::Instant,
};

use celeste_protocol::voice::{Activity, Event};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputMetrics {
    pub turn: Option<celeste_protocol::voice::TurnMetrics>,
    pub speech_ms: u64,
    pub endpoint_ms: u64,
    pub queue_ms: u64,
    pub inference_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentMetrics {
    pub segment: u64,
    pub characters: u64,
    pub samples: u64,
    pub queue_ms: u64,
    pub inference_ms: u64,
}

/// Cumulative render-callback diagnostics sampled from the playback thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackCounters {
    pub underruns: u64,
    pub underrun_frames: u64,
}

struct Response {
    id: u64,
    start: Instant,
    input: Option<InputMetrics>,
    transcribe_ms: Option<u64>,
    first_text: Option<Instant>,
    last_text: Option<Instant>,
    first_audio: Option<Instant>,
    activities: Vec<(u64, String)>,
    metrics: BTreeMap<u64, SegmentMetrics>,
    expected: BTreeSet<u64>,
    acked: BTreeSet<u64>,
    dropped_frames: u64,
    dropped_samples: u64,
    playback_start_ms: Option<u64>,
    counters_base: PlaybackCounters,
    done: bool,
    interrupted: bool,
}

impl Response {
    fn format(&self, rate: u32, counters: PlaybackCounters) -> String {
        let rate = u64::from(rate.max(1));
        let mut out = String::new();
        let mut parts: Vec<String> = Vec::new();
        if let Some(first) = self.first_text {
            parts.push(format!(
                "response → first text: {} ms",
                first.saturating_duration_since(self.start).as_millis()
            ));
        }
        if let Some(audio) = self.first_audio {
            if let Some(first) = self.first_text {
                parts.push(format!(
                    "first text → audio: {} ms",
                    audio.saturating_duration_since(first).as_millis()
                ));
            } else {
                parts.push(format!(
                    "response → audio: {} ms",
                    audio.saturating_duration_since(self.start).as_millis()
                ));
            }
            if let Some(last) = self.last_text {
                parts.push(format!(
                    "latest text → audio: {} ms",
                    audio.saturating_duration_since(last).as_millis()
                ));
            }
            if let Some(ms) = self.playback_start_ms {
                parts.push(format!("audio → playback callback: ~{ms} ms"));
                if let Some(input) = self.input {
                    // On timeout, classification ran during the silence we already counted.
                    let classification = input
                        .turn
                        .filter(|m| !m.timed_out)
                        .map_or(0, |m| m.classifier_ms);
                    let total = input.endpoint_ms
                        + classification
                        + input.queue_ms
                        + input.inference_ms
                        + audio.saturating_duration_since(self.start).as_millis() as u64
                        + ms;
                    parts.push(format!("estimated end of speech → playback: ~{total} ms"));
                }
            }
        }
        let header = if self.interrupted {
            format!("#{} timing (interrupted):", self.id)
        } else {
            format!("#{} timing:", self.id)
        };
        if parts.is_empty() {
            parts.push("no client samples".into());
        }
        let _ = writeln!(&mut out, "{header} {}", parts.join(" | "));

        if self.input.is_some() || self.transcribe_ms.is_some() {
            let mut input = Vec::new();
            if let Some(m) = self.input {
                input.push(format!("speech: {} ms", m.speech_ms));
                input.push(format!("endpoint: {} ms", m.endpoint_ms));
                if let Some(turn) = m.turn {
                    if let Some(p) = turn.probability {
                        input.push(format!(
                            "Smart Turn: {p:.3} in {} ms | continuations: {} | {}",
                            turn.classifier_ms,
                            turn.continuations,
                            if turn.timed_out {
                                "timeout"
                            } else {
                                "complete"
                            }
                        ));
                    } else {
                        input.push(
                            if turn.limit {
                                "turn limit"
                            } else {
                                "Silero fallback"
                            }
                            .into(),
                        );
                    }
                }
                input.push(format!("queue: {} ms", m.queue_ms));
                input.push(format!("inference: {} ms", m.inference_ms));
            }
            if let Some(ms) = self.transcribe_ms {
                input.push(format!("transcribing → transcript: {ms} ms"));
            }
            let _ = writeln!(&mut out, "#{} input: {}", self.id, input.join(" | "));
        }

        if !self.metrics.is_empty() {
            let segments = self.metrics.len() as u64;
            let characters: u64 = self.metrics.values().map(|m| m.characters).sum();
            let samples: u64 = self.metrics.values().map(|m| m.samples).sum();
            let queue_ms: u64 = self.metrics.values().map(|m| m.queue_ms).sum();
            let inference_ms: u64 = self.metrics.values().map(|m| m.inference_ms).sum();
            let audio_ms = samples.saturating_mul(1000) / rate;
            let _ = writeln!(
                &mut out,
                "#{} synthesis: {segments} segments | {characters} chars | {audio_ms} ms audio | queue: {queue_ms} ms | inference: {inference_ms} ms",
                self.id
            );
            for m in self.metrics.values() {
                let duration = m.samples as f64 * 1000.0 / rate as f64;
                if duration > 0.0 {
                    let rtf = m.inference_ms as f64 / duration;
                    let _ = writeln!(
                        out,
                        "  segment {}: {} chars | {:.0} ms audio | queue: {} ms | inference: {} ms | RTF {:.2}",
                        m.segment, m.characters, duration, m.queue_ms, m.inference_ms, rtf
                    );
                }
            }
        }

        let acked = self.acked.len();
        let expected = self.expected.len();
        let dropped_ms = self.dropped_samples.saturating_mul(1000) / rate;
        let dropped = match self.dropped_frames {
            0 => "0 frames".to_string(),
            1 => format!("1 frame ({dropped_ms} ms)"),
            frames => format!("{frames} frames ({dropped_ms} ms)"),
        };
        let underruns = counters
            .underruns
            .saturating_sub(self.counters_base.underruns);
        let underrun_frames = counters
            .underrun_frames
            .saturating_sub(self.counters_base.underrun_frames);
        let underrun_ms = underrun_frames.saturating_mul(1000) / rate;
        let _ = writeln!(
            &mut out,
            "#{} playback: {acked}/{expected} segments acknowledged | dropped: {dropped} | underruns: {underruns} ({underrun_ms} ms)",
            self.id
        );

        if !self.activities.is_empty() {
            let activity = self
                .activities
                .iter()
                .map(|(ms, name)| format!("+{ms} ms {name}"))
                .collect::<Vec<_>>()
                .join(" | ");
            let _ = writeln!(&mut out, "#{} activity: {activity}", self.id);
        }
        out.truncate(out.trim_end().len());
        out
    }
}

struct SessionTiming {
    rate: u32,
    pending_input: Option<InputMetrics>,
    transcribing_at: Option<Instant>,
    pending_transcribe_ms: Option<u64>,
    active: Option<Response>,
}

impl SessionTiming {
    fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            pending_input: None,
            transcribing_at: None,
            pending_transcribe_ms: None,
            active: None,
        }
    }

    /// Speech onset normally follows an explicit `Interrupted`, but finalize
    /// any still-active response so its report is not lost if the server only
    /// signals the new utterance.
    fn speech_started(&mut self, counters: PlaybackCounters) -> Option<String> {
        let mut response = self.active.take()?;
        response.interrupted = !response.done;
        Some(response.format(self.rate, counters))
    }

    fn transcribing(&mut self, now: Instant) {
        self.transcribing_at = Some(now);
    }

    /// `InputMetrics` arrives before `Transcript`; retain it for the next
    /// `ResponseStarted` instead of attaching it to an older response.
    fn input_metrics(&mut self, metrics: InputMetrics) {
        self.pending_input = Some(metrics);
    }

    fn transcript(&mut self, now: Instant) {
        if let Some(start) = self.transcribing_at.take() {
            self.pending_transcribe_ms =
                Some(now.saturating_duration_since(start).as_millis() as u64);
        }
    }

    /// Start a response and attach the input diagnostics collected for it.
    /// Returns a report for an older response that never finished.
    fn response_started(
        &mut self,
        id: u64,
        now: Instant,
        counters: PlaybackCounters,
    ) -> Option<String> {
        let previous = self
            .active
            .take()
            .map(|response| response.format(self.rate, counters));
        self.active = Some(Response {
            id,
            start: now,
            input: self.pending_input.take(),
            transcribe_ms: self.pending_transcribe_ms.take(),
            first_text: None,
            last_text: None,
            first_audio: None,
            activities: Vec::new(),
            metrics: BTreeMap::new(),
            expected: BTreeSet::new(),
            acked: BTreeSet::new(),
            dropped_frames: 0,
            dropped_samples: 0,
            playback_start_ms: None,
            counters_base: counters,
            done: false,
            interrupted: false,
        });
        previous
    }

    fn text(&mut self, id: u64, now: Instant) {
        let Some(response) = self.active.as_mut().filter(|response| response.id == id) else {
            return;
        };
        response.first_text.get_or_insert(now);
        if response.first_audio.is_none() {
            response.last_text = Some(now);
        }
    }

    fn activity(&mut self, id: u64, elapsed_ms: u64, activity: String) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.activities.push((elapsed_ms, activity));
        }
    }

    fn segment_end(&mut self, id: u64, segment: u64) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.expected.insert(segment);
        }
    }

    fn segment_metrics(&mut self, id: u64, metrics: SegmentMetrics) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.metrics.insert(metrics.segment, metrics);
        }
    }

    fn audio_arrival(&mut self, id: u64, now: Instant) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.first_audio.get_or_insert(now);
        }
    }

    fn audio_dropped(&mut self, id: u64, samples: u64) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.dropped_frames += 1;
            response.dropped_samples = response.dropped_samples.saturating_add(samples);
        }
    }

    fn played(&mut self, id: u64, segment: u64) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.acked.insert(segment);
        }
    }

    fn playback_started(&mut self, id: u64, delay_ms: u64) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.playback_start_ms = Some(delay_ms);
        }
    }

    /// End of transmission does not end playback; the report waits for the
    /// final `Played` acknowledgement or the renderer to drain the turn.
    fn done(&mut self, id: u64) {
        if let Some(response) = self.active.as_mut().filter(|response| response.id == id) {
            response.done = true;
        }
    }

    fn interrupted(&mut self, id: u64, counters: PlaybackCounters) -> Option<String> {
        if !self
            .active
            .as_ref()
            .is_some_and(|response| response.id == id)
        {
            return None;
        }
        let mut response = self.active.take()?;
        response.interrupted = true;
        Some(response.format(self.rate, counters))
    }

    fn playback_finished(&mut self, id: u64, counters: PlaybackCounters) -> Option<String> {
        if !self
            .active
            .as_ref()
            .is_some_and(|response| response.id == id && response.done)
        {
            return None;
        }
        let response = self.active.take()?;
        Some(response.format(self.rate, counters))
    }
}

/// Timing facade for the audio driver. It owns the event-to-response
/// association and tool timing that used to live in the demo event loop.
pub(super) struct Diagnostics {
    timing: SessionTiming,
    tool_starts: HashMap<String, u64>,
}

impl Diagnostics {
    pub(super) fn new() -> Self {
        Self {
            timing: SessionTiming::new(celeste_protocol::voice::OUTPUT_RATE),
            tool_starts: HashMap::new(),
        }
    }

    pub(super) fn control(&mut self, event: &Event, counters: PlaybackCounters) -> Option<String> {
        match event {
            Event::Activity {
                id,
                activity,
                elapsed_ms,
            } => {
                let label = match activity {
                    Activity::ToolStarted { call_id } => {
                        self.tool_starts.insert(call_id.clone(), *elapsed_ms);
                        "ToolStarted".into()
                    }
                    Activity::ToolFinished { call_id } => match self.tool_starts.remove(call_id) {
                        Some(start) => format!(
                            "ToolFinished (review + execution: {} ms)",
                            elapsed_ms.saturating_sub(start)
                        ),
                        None => "ToolFinished".into(),
                    },
                    Activity::SynthesisStarted { .. } | Activity::SynthesisFinished { .. } => {
                        return None;
                    }
                    _ => format!("{activity:?}"),
                };
                self.timing.activity(*id, *elapsed_ms, label);
                None
            }
            Event::Ready { .. }
            | Event::Tool { .. }
            | Event::ToolCall { .. }
            | Event::ToolCancel { .. }
            | Event::Error { .. } => None,
            Event::SpeechStarted => self.timing.speech_started(counters),
            Event::Transcribing => {
                self.timing.transcribing(Instant::now());
                None
            }
            Event::InputMetrics {
                turn,
                speech_ms,
                endpoint_ms,
                queue_ms,
                inference_ms,
            } => {
                self.timing.input_metrics(InputMetrics {
                    turn: *turn,
                    speech_ms: *speech_ms,
                    endpoint_ms: *endpoint_ms,
                    queue_ms: *queue_ms,
                    inference_ms: *inference_ms,
                });
                None
            }
            Event::Transcript { .. } => {
                self.timing.transcript(Instant::now());
                None
            }
            Event::ResponseStarted { id } | Event::VerbatimStarted { id } => {
                self.tool_starts.clear();
                self.timing.response_started(*id, Instant::now(), counters)
            }
            Event::Text { id, text } => {
                if !text.trim().is_empty() {
                    self.timing.text(*id, Instant::now());
                }
                None
            }
            Event::SegmentEnd { id, segment } => {
                self.timing.segment_end(*id, *segment);
                None
            }
            Event::SegmentMetrics {
                id,
                segment,
                characters,
                samples,
                queue_ms,
                inference_ms,
            } => {
                self.timing.segment_metrics(
                    *id,
                    SegmentMetrics {
                        segment: *segment,
                        characters: *characters,
                        samples: *samples,
                        queue_ms: *queue_ms,
                        inference_ms: *inference_ms,
                    },
                );
                None
            }
            Event::Interrupted { id } => self.timing.interrupted(*id, counters),
            Event::Done { id } => {
                self.timing.done(*id);
                None
            }
        }
    }

    pub(super) fn audio(&mut self, id: u64, now: Instant) {
        self.timing.audio_arrival(id, now);
    }

    pub(super) fn dropped(&mut self, id: u64, samples: u64) {
        self.timing.audio_dropped(id, samples);
    }

    pub(super) fn played(&mut self, id: u64, segment: u64) {
        self.timing.played(id, segment);
    }

    pub(super) fn started(&mut self, id: u64, delay_ms: u64) {
        self.timing.playback_started(id, delay_ms);
    }

    pub(super) fn finished(&mut self, id: u64, counters: PlaybackCounters) -> Option<String> {
        self.timing.playback_finished(id, counters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn input_metrics_before_transcript_attach_to_next_response() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.transcribing(base);
        timing.input_metrics(InputMetrics {
            turn: Some(celeste_protocol::voice::TurnMetrics {
                probability: Some(0.72),
                classifier_ms: 22,
                continuations: 2,
                timed_out: false,
                limit: false,
            }),
            speech_ms: 1200,
            endpoint_ms: 400,
            queue_ms: 5,
            inference_ms: 180,
        });
        timing.transcript(at(base, 210));
        assert!(
            timing
                .response_started(1, at(base, 300), PlaybackCounters::default())
                .is_none()
        );
        timing.text(1, at(base, 350));
        timing.done(1);
        let report = timing
            .playback_finished(1, PlaybackCounters::default())
            .unwrap();
        assert!(report.contains("#1 input:"), "{report}");
        assert!(report.contains("Smart Turn: 0.720 in 22 ms | continuations: 2 | complete"));
        assert!(report.contains("speech: 1200 ms"), "{report}");
        assert!(report.contains("endpoint: 400 ms"), "{report}");
        assert!(report.contains("queue: 5 ms"), "{report}");
        assert!(report.contains("inference: 180 ms"), "{report}");
        assert!(
            report.contains("transcribing → transcript: 210 ms"),
            "{report}"
        );
    }

    #[test]
    fn later_input_metrics_replace_an_empty_turns_metrics_before_response() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.input_metrics(InputMetrics {
            speech_ms: 900,
            ..Default::default()
        });
        timing.input_metrics(InputMetrics {
            speech_ms: 300,
            ..Default::default()
        });
        timing.response_started(2, base, PlaybackCounters::default());
        timing.done(2);
        let report = timing
            .playback_finished(2, PlaybackCounters::default())
            .unwrap();
        assert!(report.contains("#2 input: speech: 300 ms"), "{report}");
        assert!(!report.contains("speech: 900 ms"), "{report}");
    }

    #[test]
    fn done_before_final_played_waits_for_playback_finish() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.response_started(1, base, PlaybackCounters::default());
        timing.segment_end(1, 1);
        timing.segment_end(1, 2);
        timing.played(1, 1);
        assert!(
            timing
                .playback_finished(1, PlaybackCounters::default())
                .is_none(),
            "playback cannot finish before Done"
        );
        timing.done(1);
        timing.played(1, 2);
        let report = timing
            .playback_finished(1, PlaybackCounters::default())
            .unwrap();
        assert!(report.contains("2/2 segments acknowledged"), "{report}");
        assert!(
            timing
                .playback_finished(1, PlaybackCounters::default())
                .is_none()
        );
    }

    #[test]
    fn interruption_reports_partial_playback_and_diagnostics() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.response_started(
            1,
            base,
            PlaybackCounters {
                underruns: 5,
                underrun_frames: 100,
            },
        );
        timing.segment_end(1, 1);
        timing.segment_end(1, 2);
        timing.played(1, 1);
        timing.audio_dropped(1, 2048);
        timing.audio_arrival(1, at(base, 50));
        timing.playback_started(1, 500);
        let report = timing
            .interrupted(
                1,
                PlaybackCounters {
                    underruns: 7,
                    underrun_frames: 300,
                },
            )
            .unwrap();
        assert!(report.contains("#1 timing (interrupted):"), "{report}");
        assert!(report.contains("1/2 segments acknowledged"), "{report}");
        assert!(report.contains("dropped: 1 frame (2048 ms)"), "{report}");
        assert!(report.contains("underruns: 2 (200 ms)"), "{report}");
        assert!(
            report.contains("audio → playback callback: ~500 ms"),
            "{report}"
        );
        assert!(timing.interrupted(1, PlaybackCounters::default()).is_none());
    }

    #[test]
    fn timing_and_synthesis_are_consolidated_on_one_report() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.response_started(1, base, PlaybackCounters::default());
        timing.text(1, at(base, 100));
        timing.activity(1, 100, "FirstText".into());
        timing.text(1, at(base, 250));
        timing.activity(1, 260, "FirstPhraseQueued".into());
        timing.audio_arrival(1, at(base, 400));
        timing.playback_started(1, 20);
        timing.segment_end(1, 1);
        timing.segment_metrics(
            1,
            SegmentMetrics {
                segment: 1,
                characters: 12,
                samples: 1000,
                queue_ms: 3,
                inference_ms: 40,
            },
        );
        timing.played(1, 1);
        timing.done(1);
        let report = timing
            .playback_finished(1, PlaybackCounters::default())
            .unwrap();
        assert!(report.contains(
            "#1 timing: response → first text: 100 ms | first text → audio: 300 ms | latest text → audio: 150 ms | audio → playback callback: ~20 ms"
        ), "{report}");
        assert!(
            report.contains("#1 synthesis: 1 segments | 12 chars | 1000 ms audio | queue: 3 ms | inference: 40 ms"),
            "{report}"
        );
        assert!(
            report.contains(
                "#1 playback: 1/1 segments acknowledged | dropped: 0 frames | underruns: 0 (0 ms)"
            ),
            "{report}"
        );
        assert!(
            report.contains("#1 activity: +100 ms FirstText | +260 ms FirstPhraseQueued"),
            "{report}"
        );
        assert!(!report.ends_with('\n'), "{report:?}");
    }

    #[test]
    fn speech_started_finalizes_an_unfinished_response_once() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.response_started(1, base, PlaybackCounters::default());
        timing.text(1, at(base, 10));
        let report = timing.speech_started(PlaybackCounters::default()).unwrap();
        assert!(report.contains("#1 timing (interrupted):"), "{report}");
        assert!(timing.speech_started(PlaybackCounters::default()).is_none());
    }

    #[test]
    fn response_started_flushes_an_unfinished_previous_response() {
        let base = Instant::now();
        let mut timing = SessionTiming::new(1000);
        timing.response_started(1, base, PlaybackCounters::default());
        timing.text(1, at(base, 10));
        let report = timing
            .response_started(2, at(base, 100), PlaybackCounters::default())
            .unwrap();
        assert!(report.starts_with("#1 timing:"), "{report}");
        assert!(report.contains("response → first text: 10 ms"), "{report}");
        timing.done(2);
        assert!(
            timing
                .playback_finished(2, PlaybackCounters::default())
                .is_some()
        );
    }

    #[test]
    fn diagnostics_forward_control_and_playback_events() {
        let mut diagnostics = Diagnostics::new();
        let counters = PlaybackCounters::default();
        let base = Instant::now();
        assert!(
            diagnostics
                .control(&Event::Transcribing, counters)
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::InputMetrics {
                        turn: None,
                        speech_ms: 1200,
                        endpoint_ms: 400,
                        queue_ms: 5,
                        inference_ms: 180,
                    },
                    counters,
                )
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::Transcript {
                        text: "hello".into(),
                    },
                    counters,
                )
                .is_none()
        );
        assert!(
            diagnostics
                .control(&Event::ResponseStarted { id: 1 }, counters)
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::Activity {
                        id: 1,
                        activity: Activity::ToolStarted {
                            call_id: "call-1".into(),
                        },
                        elapsed_ms: 100,
                    },
                    counters,
                )
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::Activity {
                        id: 1,
                        activity: Activity::ToolFinished {
                            call_id: "call-1".into(),
                        },
                        elapsed_ms: 250,
                    },
                    counters,
                )
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::Activity {
                        id: 1,
                        activity: Activity::SynthesisStarted { segment: 1 },
                        elapsed_ms: 260,
                    },
                    counters,
                )
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::Text {
                        id: 1,
                        text: "hello".into(),
                    },
                    counters,
                )
                .is_none()
        );
        diagnostics.audio(1, at(base, 400));
        assert!(
            diagnostics
                .control(&Event::SegmentEnd { id: 1, segment: 1 }, counters)
                .is_none()
        );
        assert!(
            diagnostics
                .control(
                    &Event::SegmentMetrics {
                        id: 1,
                        segment: 1,
                        characters: 5,
                        samples: 44_100,
                        queue_ms: 2,
                        inference_ms: 40,
                    },
                    counters,
                )
                .is_none()
        );
        diagnostics.played(1, 1);
        diagnostics.started(1, 12);
        diagnostics.dropped(1, 44_100);
        assert!(
            diagnostics
                .control(&Event::Done { id: 1 }, counters)
                .is_none()
        );
        let report = diagnostics.finished(1, counters).unwrap();
        assert!(report.contains("#1 input:"), "{report}");
        assert!(report.contains("speech: 1200 ms"), "{report}");
        assert!(report.contains("endpoint: 400 ms"), "{report}");
        assert!(
            report.contains(
                "#1 synthesis: 1 segments | 5 chars | 1000 ms audio | queue: 2 ms | inference: 40 ms"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "#1 playback: 1/1 segments acknowledged | dropped: 1 frame (1000 ms) | underruns: 0 (0 ms)"
            ),
            "{report}"
        );
        assert!(
            report.contains(
                "#1 activity: +100 ms ToolStarted | +250 ms ToolFinished (review + execution: 150 ms)"
            ),
            "{report}"
        );
        assert!(
            report.contains("audio → playback callback: ~12 ms"),
            "{report}"
        );
        assert!(diagnostics.finished(1, counters).is_none());
    }

    #[test]
    fn diagnostics_finalize_unfinished_responses_on_speech_and_interrupt() {
        let counters = PlaybackCounters::default();
        let mut diagnostics = Diagnostics::new();
        assert!(
            diagnostics
                .control(&Event::ResponseStarted { id: 1 }, counters)
                .is_none()
        );
        let report = diagnostics
            .control(&Event::SpeechStarted, counters)
            .unwrap();
        assert!(report.contains("#1 timing (interrupted):"), "{report}");
        assert!(
            diagnostics
                .control(&Event::ResponseStarted { id: 2 }, counters)
                .is_none()
        );
        let report = diagnostics
            .control(&Event::Interrupted { id: 2 }, counters)
            .unwrap();
        assert!(report.contains("#2 timing (interrupted):"), "{report}");
        assert!(diagnostics.finished(2, counters).is_none());
    }
}

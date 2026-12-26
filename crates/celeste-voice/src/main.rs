use celeste_audio as audio;

#[derive(clap::Args)]
struct AudioArgs {
    /// Use raw audio or native echo cancellation (macOS).
    #[arg(long, value_parser = parse_audio)]
    audio: Option<audio::Mode>,
    #[arg(long)]
    meter: bool,
    #[arg(long, default_value_t = 0.55)]
    vad_threshold: f32,
}
impl AudioArgs {
    fn devices(&self) -> audio::Options {
        audio::Options {
            audio: self.audio,
            meter: self.meter,
        }
    }
}
fn parse_audio(value: &str) -> Result<audio::Mode, String> {
    match value {
        "raw" => Ok(audio::Mode::Raw),
        #[cfg(target_os = "macos")]
        "native" => Ok(audio::Mode::Native),
        _ => Err("expected raw, or native on macOS".into()),
    }
}
mod chat;
mod chunker;
mod llm;
mod speech;
mod tts;

use anyhow::Result;
use clap::{Parser, Subcommand};
use speech::{Listener, Stt, Transcript};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "target/voice-models")]
    models: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Transcribe the default microphone locally until Ctrl-C.
    Listen {
        /// Candidate pause: 300 ms with Smart Turn, otherwise 400 ms.
        #[arg(long, value_parser = clap::value_parser!(u32).range(100..=2000))]
        silence_ms: Option<u32>,
        #[arg(long, value_enum, default_value = "parakeet")]
        stt: Stt,
        /// Run both models on the same input, with Parakeet as the final transcript.
        #[arg(long, conflicts_with = "stt")]
        compare: bool,
        #[command(flatten)]
        audio: AudioArgs,
        /// Compare normal turn detection with a local six-second Parakeet decode.
        #[arg(long, conflicts_with_all = ["stt", "compare"])]
        probe: bool,
        /// Diagnose thinking pauses using the local Smart Turn classifier and Parakeet.
        #[arg(long, conflicts_with_all = ["probe", "compare"])]
        smart_turn: bool,
        /// Minimum probability for committing a turn at a Silero pause.
        #[arg(long, requires = "smart_turn", default_value_t = 0.7)]
        turn_threshold: f32,
        /// Total silence before an incomplete turn is committed anyway.
        #[arg(long, requires = "smart_turn", default_value_t = 2000)]
        turn_timeout_ms: u32,
    },
    /// Converse via Fireworks with persistent duplex audio.
    Chat {
        #[command(flatten)]
        audio: AudioArgs,
        #[arg(long, default_value = llm::DEFAULT_MODEL)]
        model: String,
        #[arg(long, default_value_t = 400, value_parser = clap::value_parser!(u32).range(100..=2000))]
        silence_ms: u32,
        #[arg(long, value_enum, default_value = "parakeet")]
        stt: Stt,
        #[command(flatten)]
        selection: tts::Selection,
    },
    /// Compare local voices on the same line, loading each engine once.
    Voices(tts::Audition),
    /// Synthesize one utterance on the default output device.
    Speak {
        text: String,
        /// Start playing the first phrase while synthesizing the rest.
        #[arg(long)]
        stream: bool,
        #[command(flatten)]
        selection: tts::Selection,
    },
}

fn main() -> Result<()> {
    let args = Args::parse();
    let start = Instant::now();
    match args.command {
        Command::Listen {
            silence_ms,
            mut audio,
            probe,
            smart_turn,
            turn_threshold,
            turn_timeout_ms,
            stt,
            compare,
        } => {
            let silence_ms = silence_ms.unwrap_or(if smart_turn {
                celeste_voice::turn::SILENCE_MS
            } else {
                400
            });
            if smart_turn {
                use celeste_voice::turn::{SmartListener, TurnEvent};
                anyhow::ensure!(
                    matches!(stt, Stt::Parakeet),
                    "--smart-turn requires Parakeet"
                );
                let mut listener = SmartListener::load(
                    &args.models,
                    silence_ms,
                    audio.vad_threshold,
                    turn_threshold,
                    turn_timeout_ms,
                )?;
                eprintln!(
                    "Smart Turn v3.2 loaded in {:.0?}; pause {silence_ms} ms, threshold {turn_threshold}, timeout {turn_timeout_ms} ms",
                    start.elapsed()
                );
                return audio::listen(&audio.devices(), |frame| {
                    listener.push(frame, |event| match event {
                        TurnEvent::Started => eprintln!("Speech started"),
                        TurnEvent::Resumed => {
                            eprintln!("Speech resumed — continuing the same turn")
                        }
                        TurnEvent::Prediction {
                            probability,
                            elapsed,
                            complete,
                        } => eprintln!(
                            "Smart Turn: {probability:.3} in {elapsed:.1?} — {}",
                            if complete {
                                "complete"
                            } else {
                                "incomplete, waiting..."
                            }
                        ),
                        TurnEvent::Timeout => eprintln!("Silence timeout — committing turn"),
                        TurnEvent::Limit => eprintln!("30 second limit — committing turn"),
                        TurnEvent::Transcribing => (),
                        TurnEvent::Final { text, elapsed, .. } => {
                            println!("Transcript (Parakeet {elapsed:.0?}): {text}")
                        }
                    })?;
                    Ok(std::ops::ControlFlow::Continue(()))
                });
            }
            audio.meter |= probe;
            let mut listener = Listener::new(
                &args.models,
                silence_ms,
                stt,
                compare,
                audio.vad_threshold,
                audio.meter,
            )?;
            eprintln!("Loaded in {:.0?}", start.elapsed());
            let mut window = Vec::new();
            if probe {
                eprintln!(
                    "Speak after Listening, then pause. Probe stops automatically after six seconds."
                );
            }
            audio::listen(&audio.devices(), |frame| {
                if probe {
                    window.extend_from_slice(frame);
                }
                match listener.push(frame)? {
                    Some(Transcript::Partial(text)) if !compare => eprintln!("… {text}"),
                    Some(Transcript::Final(text)) if !text.is_empty() => println!("{text}"),
                    _ => (),
                }
                Ok(if window.len() >= 6 * 16_000 {
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                })
            })?;
            if probe {
                if listener.speaking() {
                    eprintln!("Silero: still waiting for end of speech");
                }
                let text = listener.decode_window(&window)?;
                println!("Full window (no VAD): {text:?}");
            }
            Ok(())
        }
        Command::Chat {
            audio,
            model,
            stt,
            silence_ms,
            selection,
        } => chat::run(&args.models, &model, silence_ms, selection, stt, audio),
        Command::Voices(audition) => audition.run(&args.models),
        Command::Speak {
            text,
            stream,
            selection,
        } => {
            let (tts, voice) = selection.load(&args.models)?;
            let speed = selection.speed;
            if stream {
                chat::preview(tts, &text, voice, speed)
            } else {
                let audio = tts.synthesize(&text, voice, speed)?;
                audio::play(audio.samples(), audio.sample_rate())
            }
        }
    }
}

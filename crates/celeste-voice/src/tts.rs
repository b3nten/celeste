//! Local voice-pack selection and auditioning for the developer harness.
//! Model loading and synthesis live in the shared `voice` module so the
//! inference library can reuse them without audio device dependencies.
use crate::audio;
#[path = "voice.rs"]
mod voice;
pub use self::voice::{Engine, Synth};
use anyhow::Result;
use clap::{Args, ValueEnum};
use std::path::Path;

#[derive(Args)]
pub struct Selection {
    #[arg(long, value_enum, default_value = "supertonic")]
    tts: Engine,
    /// Voice ID (default: 3 for Supertonic, 0 for other engines).
    #[arg(long)]
    voice: Option<i32>,
    #[arg(long, default_value_t = 1.0)]
    pub speed: f32,
}

impl Selection {
    fn voice_id(&self) -> i32 {
        self.voice
            .unwrap_or(if self.tts == Engine::Supertonic { 3 } else { 0 })
    }

    pub fn load(&self, root: &Path) -> Result<(Synth, i32)> {
        let synth = Synth::load(root, self.tts)?;
        let voice = self.voice_id();
        synth.validate(voice, self.speed)?;
        eprintln!("Using {:?} voice {voice}", self.tts);
        Ok((synth, voice))
    }
}

#[derive(Args)]
pub struct Audition {
    /// Limit the comparison to one or more models (comma-separated).
    #[arg(long, value_enum, value_delimiter = ',')]
    tts: Vec<Engine>,
    /// Try every voice rather than just voice 0.
    #[arg(long, conflicts_with = "voice")]
    all: bool,
    /// Try specific voice IDs, e.g. --voice 0,2,4.
    #[arg(long, value_delimiter = ',')]
    voice: Vec<i32>,
    /// Print available voice ranges without playing anything.
    #[arg(long, conflicts_with_all = ["bench", "all", "voice"])]
    list: bool,
    /// Measure first and repeat synthesis without opening an audio device.
    #[arg(long)]
    bench: bool,
    #[arg(default_value = "Hey, I found the problem. Want me to walk you through it?")]
    text: String,
}

impl Audition {
    pub fn run(self, root: &Path) -> Result<()> {
        let mut models = self.tts;
        if models.is_empty() {
            models.extend(
                Engine::value_variants()
                    .iter()
                    .copied()
                    .filter(|m| root.join(m.folder()).is_dir()),
            );
        }
        anyhow::ensure!(
            !models.is_empty(),
            "no voice packs found; run sh crates/celeste-voice/models.sh"
        );
        for engine in models {
            let synth = Synth::load(root, engine)?;
            let name = engine.to_possible_value().unwrap();
            if self.list {
                println!(
                    "--tts {} --voice 0..={}{}",
                    name.get_name(),
                    synth.count() - 1,
                    if engine == Engine::Pocket {
                        " (0: bria, 1: loona)"
                    } else {
                        ""
                    }
                );
                continue;
            }
            let voices = if self.all {
                (0..synth.count()).collect()
            } else if self.voice.is_empty() {
                vec![0]
            } else {
                self.voice.clone()
            };
            for id in voices {
                synth.validate(id, 1.)?;
                let label = if engine == Engine::Pocket {
                    self::voice::REFERENCES[id as usize]
                } else {
                    ""
                };
                eprintln!("\n--tts {} --voice {id} {label}", name.get_name());
                let speech = synth.synthesize(&self.text, id, 1.)?;
                if self.bench {
                    synth.synthesize(&self.text, id, 1.)?;
                } else {
                    audio::play(speech.samples(), speech.sample_rate())?;
                }
            }
        }
        Ok(())
    }
}

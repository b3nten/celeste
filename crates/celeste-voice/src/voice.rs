//! Voice pack loading and synthesis shared by the inference library and the
//! standalone developer harness. This module does no audio device I/O.

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use sherpa_onnx::{GeneratedAudio, GenerationConfig, OfflineTts, OfflineTtsConfig, Wave};
use std::{path::Path, time::Instant};

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq)]
pub enum Engine {
    Kokoro,
    Supertonic,
    Pocket,
    Kitten,
    #[value(name = "kokoro-v1")]
    KokoroV1,
}

impl Engine {
    pub(crate) fn folder(self) -> &'static str {
        match self {
            Self::Kokoro => "kokoro-en-v0_19",
            Self::Supertonic => "sherpa-onnx-supertonic-3-tts-int8-2026-05-11",
            Self::Pocket => "sherpa-onnx-pocket-tts-int8-2026-01-26",
            Self::Kitten => "kitten-mini-en-v0_8",
            Self::KokoroV1 => "kokoro-int8-multi-lang-v1_1",
        }
    }
}

pub(crate) const REFERENCES: [&str; 2] = ["bria", "loona"];

pub struct Synth {
    engine: Engine,
    model: OfflineTts,
    references: Vec<(Vec<f32>, i32)>,
    verbose: bool,
}

impl Synth {
    #[allow(dead_code)]
    pub fn load(root: &Path, engine: Engine) -> Result<Self> {
        Self::load_inner(root, engine, true)
    }

    /// Load without progress logging for the inference library.
    #[allow(dead_code)]
    pub(crate) fn load_quiet(root: &Path, engine: Engine) -> Result<Self> {
        Self::load_inner(root, engine, false)
    }

    fn load_inner(root: &Path, engine: Engine, verbose: bool) -> Result<Self> {
        let start = Instant::now();
        let dir = root.join(engine.folder());
        let setup = if matches!(engine, Engine::Kokoro | Engine::Supertonic) {
            "models"
        } else {
            "voices"
        };
        ensure!(
            dir.is_dir(),
            "missing {}; run sh crates/celeste-voice/{setup}.sh",
            dir.display()
        );
        let file = |name: &str| -> Result<String> {
            let path = dir.join(name);
            ensure!(path.is_file(), "missing {}", path.display());
            Ok(path
                .to_str()
                .context("model paths must be UTF-8")?
                .to_owned())
        };
        let mut config = OfflineTtsConfig::default();
        let model = &mut config.model;
        model.num_threads = 2;
        let mut references = Vec::new();
        match engine {
            Engine::Kokoro | Engine::KokoroV1 => {
                let m = &mut model.kokoro;
                m.voices = Some(file("voices.bin")?);
                m.tokens = Some(file("tokens.txt")?);
                if engine == Engine::Kokoro {
                    m.model = Some(file("model.onnx")?);
                    m.lexicon = Some(file("../lexicon-en-us.txt")?);
                } else {
                    m.model = Some(file("model.int8.onnx")?);
                    m.lexicon = Some(file("lexicon-us-en.txt")?);
                }
            }
            Engine::Kitten => {
                let m = &mut model.kitten;
                m.model = Some(file("model.onnx")?);
                m.voices = Some(file("voices.bin")?);
                m.tokens = Some(file("tokens.txt")?);
                m.lexicon = Some(file("../lexicon-en-us.txt")?);
            }
            Engine::Supertonic => {
                let m = &mut model.supertonic;
                m.duration_predictor = Some(file("duration_predictor.int8.onnx")?);
                m.text_encoder = Some(file("text_encoder.int8.onnx")?);
                m.vector_estimator = Some(file("vector_estimator.int8.onnx")?);
                m.vocoder = Some(file("vocoder.int8.onnx")?);
                m.tts_json = Some(file("tts.json")?);
                m.unicode_indexer = Some(file("unicode_indexer.bin")?);
                m.voice_style = Some(file("voice.bin")?);
            }
            Engine::Pocket => {
                let m = &mut model.pocket;
                m.lm_flow = Some(file("lm_flow.int8.onnx")?);
                m.lm_main = Some(file("lm_main.int8.onnx")?);
                m.encoder = Some(file("encoder.onnx")?);
                m.decoder = Some(file("decoder.int8.onnx")?);
                m.text_conditioner = Some(file("text_conditioner.onnx")?);
                m.vocab_json = Some(file("vocab.json")?);
                m.token_scores_json = Some(file("token_scores.json")?);
                m.voice_embedding_cache_capacity = REFERENCES.len() as i32;
                for name in REFERENCES {
                    let wav = Wave::read(&file(&format!("test_wavs/{name}.wav"))?)
                        .context("reading Pocket reference")?;
                    references.push((wav.samples().to_vec(), wav.sample_rate()));
                }
            }
        }
        let model = OfflineTts::create(&config).with_context(|| format!("loading {engine:?}"))?;
        let synth = Self {
            engine,
            model,
            references,
            verbose,
        };
        ensure!(
            synth.count() > 0 && synth.sample_rate() > 0,
            "invalid {engine:?} metadata"
        );
        if verbose {
            eprintln!(
                "{engine:?}: loaded in {:.0?}, voices 0–{}, {} Hz",
                start.elapsed(),
                synth.count() - 1,
                synth.sample_rate()
            );
        }
        Ok(synth)
    }

    pub fn count(&self) -> i32 {
        if self.engine == Engine::Pocket {
            self.references.len() as i32
        } else {
            self.model.num_speakers()
        }
    }

    pub fn sample_rate(&self) -> i32 {
        self.model.sample_rate()
    }

    pub fn validate(&self, voice: i32, speed: f32) -> Result<()> {
        ensure!(
            (0..self.count()).contains(&voice),
            "voice must be 0 through {}",
            self.count() - 1
        );
        ensure!(
            (0.5..=2.).contains(&speed),
            "speed must be between 0.5 and 2"
        );
        Ok(())
    }

    fn generate(&self, text: &str, voice: i32, speed: f32) -> Result<GeneratedAudio> {
        self.validate(voice, speed)?;
        ensure!(!text.trim().is_empty(), "expected non-empty text");
        let mut config = GenerationConfig {
            sid: voice,
            speed,
            ..Default::default()
        };
        if self.engine == Engine::Pocket {
            let (samples, rate) = &self.references[voice as usize];
            config.sid = 0;
            config.reference_audio = Some(samples.clone());
            config.reference_sample_rate = *rate;
        }
        if self.engine == Engine::Supertonic {
            config.extra = Some([("lang".into(), "en".into())].into());
        }
        let audio = self
            .model
            .generate_with_config(text, &config, None::<fn(&[f32], f32) -> bool>)
            .context("speech synthesis failed")?;
        ensure!(
            !audio.samples().is_empty() && audio.sample_rate() == self.sample_rate(),
            "invalid speech output"
        );
        Ok(audio)
    }

    pub fn synthesize(&self, text: &str, voice: i32, speed: f32) -> Result<GeneratedAudio> {
        let start = Instant::now();
        let audio = self.generate(text, voice, speed)?;
        if self.verbose {
            let elapsed = start.elapsed().as_secs_f32();
            let duration = audio.samples().len() as f32 / audio.sample_rate() as f32;
            eprintln!(
                "{:?}: {elapsed:.3}s for {duration:.2}s audio (RTF {:.2})",
                self.engine,
                elapsed / duration
            );
        }
        Ok(audio)
    }
}

//! Fixed local speech inference for the Celeste server.
//!
//! The public surface intentionally exposes only one fixed model setup:
//! shared Parakeet TDT recognition with independent Silero VAD turn state per
//! listener, and Supertonic voice 3 synthesis at 44.1 kHz, speed 1.0.

#![cfg(feature = "inference")]

mod chunker;
mod speech;
#[cfg(feature = "smart-turn")]
pub mod turn;
mod voice;

// Keep the model module reachable at the same crate path in both the library
// and the standalone developer binary.
mod tts {
    pub use crate::voice::{Engine, Synth};
}

pub use chunker::Chunker;
pub use speech::{InputMetrics, Listener, Speech, Transcript};

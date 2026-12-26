//! A small Bevy showcase for the Celeste realtime assistant.
//!
//! The portrait is a Rust port of the `avatar_demos/ada.html` talking
//! portrait. [`portrait`] owns the simulation (idles, moods, mouse look,
//! lip-sync plan clock) and paints the 336×372 scene with [`canvas`]; the
//! `bevy` feature adds the window, voice worker and GPU character-grid pass.

pub mod canvas;
mod draw;
pub mod portrait;
pub mod speech;

#[cfg(feature = "bevy")]
mod app;

#[cfg(feature = "bevy")]
mod grid;

#[cfg(feature = "bevy")]
pub fn run() -> anyhow::Result<()> {
    app::run()
}

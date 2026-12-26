#[cfg(feature = "bevy")]
fn main() -> anyhow::Result<()> {
    celeste_avatar::run()
}

#[cfg(not(feature = "bevy"))]
fn main() {
    eprintln!("Build with --features bevy to run the avatar demo.");
}

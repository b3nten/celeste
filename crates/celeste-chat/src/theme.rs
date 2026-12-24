use ratatui::style::Color;
use std::{io, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Theme {
    #[default]
    HeavenlyGarden,
    RoseCathedral,
    CelestialDream,
}

impl Theme {
    pub const ALL: [Self; 3] = [
        Self::HeavenlyGarden,
        Self::RoseCathedral,
        Self::CelestialDream,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::HeavenlyGarden => "Heavenly Garden",
            Self::RoseCathedral => "Rose Cathedral",
            Self::CelestialDream => "Celestial Dream",
        }
    }
}

fn path() -> io::Result<PathBuf> {
    celeste_protocol::config_dir()
        .map(|dir| dir.join("theme"))
        .ok_or_else(|| io::Error::other("No Celeste config directory"))
}

pub fn load() {
    let saved = path().and_then(std::fs::read_to_string).unwrap_or_default();
    set(Theme::ALL
        .into_iter()
        .find(|t| t.name() == saved.trim())
        .unwrap_or_default());
}

pub fn select(theme: Theme) -> io::Result<()> {
    #[cfg(not(test))]
    {
        let file = path()?;
        std::fs::create_dir_all(file.parent().unwrap())?;
        std::fs::write(file, theme.name())?;
    }
    set(theme);
    Ok(())
}

// The terminal has one palette, even if the async runtime moves the UI task.
#[cfg(not(test))]
static CURRENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
thread_local! { static CURRENT: std::cell::Cell<Theme> = std::cell::Cell::default(); }

fn set(theme: Theme) {
    #[cfg(not(test))]
    CURRENT.store(theme as usize, std::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    CURRENT.set(theme);
}

pub fn current() -> Theme {
    #[cfg(not(test))]
    return Theme::ALL[CURRENT.load(std::sync::atomic::Ordering::Relaxed)];
    #[cfg(test)]
    CURRENT.get()
}

macro_rules! color {
    ($role:ident, $garden:expr, $cathedral:expr, $dream:expr) => {
        pub fn $role() -> Color {
            let rgb = match current() {
                Theme::HeavenlyGarden => $garden,
                Theme::RoseCathedral => $cathedral,
                Theme::CelestialDream => $dream,
            };
            Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
        }
    };
}

color!(accent, 0xF2D398, 0xEFD5A4, 0xF5DDA6);
color!(lavender, 0xC9B6F2, 0xC5AEDB, 0xD9B2EE);
color!(pink, 0xF0B6CE, 0xEAB0C5, 0xF3B9D6);
color!(secondary, 0xA9CFF0, 0xAEC8DD, 0xB8B9FA);
color!(mint, 0xA8DEC9, 0xB5D4BF, 0xA1E0D5);
color!(peach, 0xF5BC98, 0xEFB998, 0xA5DAF0);
color!(rose, 0xEB879D, 0xDA8796, 0xF58CA9);
color!(ink, 0xF5F0EB, 0xF6EFE5, 0xF1EFFA);
color!(dim, 0x9693AB, 0xA8959E, 0x9397BD);

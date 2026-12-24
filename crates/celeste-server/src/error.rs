//! Error types shared across `celeste-server`.

/// Errors produced while loading or managing the server's state.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error("could not locate a config directory: set XDG_CONFIG_HOME or HOME")]
    MissingConfigDir,

    #[error("server is already running")]
    ServerAlreadyRunning,

    #[error("server (pid {pid}) did not exit in time")]
    StopTimeout { pid: u32 },

    #[error("stopping the server is not supported on this platform")]
    UnsupportedPlatform,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to parse config file: {0}")]
    Deserialize(#[from] ron::de::SpannedError),

    #[error("failed to serialize config: {0}")]
    Serialize(#[from] ron::Error),
}

/// Convenience result alias for `celeste-server`.
pub type Result<T> = std::result::Result<T, ServerError>;

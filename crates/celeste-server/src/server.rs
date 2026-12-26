//! The celeste server.

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{Result, ServerError};
use crate::{registry::Registry, transport};
use celeste_agent::ThreadId;
use celeste_core::{Model, ModelError, ToolExecutor, Toolbox};
use std::sync::Arc;

/// File name of the pidfile, inside the config directory.
pub const PID_FILE_NAME: &str = "server.pid";

/// The long-running celeste server.
#[derive(Clone)]
pub struct Server {
    config_dir: PathBuf,
    config_path: PathBuf,
    config: Config,
    pub(crate) workspaces: Option<crate::workspace::Workspaces>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) resolve: Arc<Resolver>,
    pub(crate) custom_resolver: bool,
    pub(crate) executor: Arc<dyn Fn(ThreadId) -> Arc<dyn ToolExecutor> + Send + Sync>,
}

impl Server {
    /// Load the config from the user's config directory, creating the directory
    /// and a default config file on first run.
    pub fn load_or_init() -> Result<Self> {
        Self::load_or_init_in(config_dir()?)
    }

    /// Like [`Server::load_or_init`], but with an explicit config directory.
    ///
    /// Useful for tests and for tools that need to operate on a specific
    /// config root.
    pub fn load_or_init_in(config_dir: impl Into<PathBuf>) -> Result<Self> {
        let config_dir = config_dir.into();
        let config_path = config_dir.join(Config::FILE_NAME);
        let config = Config::load_or_init(&config_dir)?;
        let registry = Arc::new(Registry::new(&config_dir)?);
        let models = registry.clone();
        Ok(Self {
            config_dir,
            config_path,
            config,
            workspaces: None,
            registry,
            custom_resolver: false,
            resolve: Arc::new(move |provider, model| models.resolve(provider, model)),
            executor: Arc::new(|_| Arc::new(Toolbox::new())),
        })
    }

    /// The config directory (`~/.config/celeste` by default).
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// The full path to the config file (`~/.config/celeste/config.ron` by default).
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The full path to the pidfile that tracks the running server.
    pub fn pid_path(&self) -> PathBuf {
        pid_path_in(&self.config_dir)
    }

    /// The currently loaded configuration.
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Re-read the config file from disk, replacing the in-memory config.
    pub fn reload(&mut self) -> Result<()> {
        let mut updated = self.clone();
        updated.config = Config::load(&self.config_path)?;
        if self.workspaces.is_some() {
            updated = updated.with_configured_workspace()?;
        }
        *self = updated;
        Ok(())
    }

    /// Override provider selection, e.g. with a fixed, local model.
    pub fn with_resolver(
        mut self,
        resolve: impl Fn(&str, &str) -> celeste_core::Result<Arc<dyn Model>> + Send + Sync + 'static,
    ) -> Self {
        self.resolve = Arc::new(resolve);
        self.custom_resolver = true;
        self
    }

    pub(crate) fn resolve_agent(
        &self,
        provider: &str,
        model: &str,
    ) -> celeste_core::Result<Arc<dyn Model>> {
        require_agent(self.resolve_model(provider, model)?)
    }

    pub(crate) fn resolve_model(
        &self,
        provider: &str,
        model: &str,
    ) -> celeste_core::Result<Arc<dyn Model>> {
        (self.resolve)(provider, model)
    }

    pub fn with_executor(self, tools: Arc<dyn ToolExecutor>) -> Self {
        self.with_executor_factory(move |_| tools.clone())
    }

    /// Invoked once per live session. Defaults to an empty toolbox.
    pub fn with_executor_factory(
        mut self,
        factory: impl Fn(ThreadId) -> Arc<dyn ToolExecutor> + Send + Sync + 'static,
    ) -> Self {
        self.workspaces = None;
        self.executor = Arc::new(factory);
        self
    }

    /// Open the loopback listener and publish discovery information before returning.
    pub async fn bind(self) -> Result<transport::Listener> {
        transport::Listener::bind(self).await
    }

    pub fn run(self) -> Result<()> {
        tokio::runtime::Runtime::new()?.block_on(async { self.bind().await?.serve().await })
    }
}

pub(crate) type Resolver =
    dyn Fn(&str, &str) -> std::result::Result<Arc<dyn Model>, ModelError> + Send + Sync;

/// Path to the pidfile inside `config_dir`.
pub fn pid_path_in(config_dir: &Path) -> PathBuf {
    config_dir.join(PID_FILE_NAME)
}

/// Resolve the celeste config directory.
///
/// Follows the XDG convention on unix (including macOS, matching the
/// `~/.config/celeste` paths in the architecture diagram): `$XDG_CONFIG_HOME/celeste`
/// or `~/.config/celeste`. On Windows it falls back to `%APPDATA%\celeste`.
pub fn config_dir() -> Result<PathBuf> {
    celeste_protocol::config_dir().ok_or(ServerError::MissingConfigDir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    fn temp_config_dir() -> PathBuf {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("celeste-server-test-{}-{n}", std::process::id()))
    }

    #[test]
    fn first_run_creates_config_dir_and_file() {
        let dir = temp_config_dir();
        let server = Server::load_or_init_in(&dir).unwrap();

        assert_eq!(server.config_dir(), dir);
        assert_eq!(server.config_path(), dir.join(Config::FILE_NAME));
        assert_eq!(server.config(), &Config::default());
        assert!(server.config_path().is_file());
    }

    #[test]
    fn second_run_loads_existing_config() {
        let dir = temp_config_dir();

        let first = Server::load_or_init_in(&dir).unwrap();
        drop(first);

        let modified = Config {
            version: 3,
            ..Config::default()
        };
        modified.save(&dir.join(Config::FILE_NAME)).unwrap();

        let second = Server::load_or_init_in(&dir).unwrap();
        assert_eq!(second.config().version, 3);
    }

    #[test]
    fn reload_re_reads_config_from_disk() {
        let dir = temp_config_dir();
        let mut server = Server::load_or_init_in(&dir).unwrap();

        let modified = Config {
            version: 7,
            ..Config::default()
        };
        modified.save(server.config_path()).unwrap();

        server.reload().unwrap();
        assert_eq!(server.config().version, 7);
    }
}

pub(crate) fn require_agent(model: Arc<dyn Model>) -> celeste_core::Result<Arc<dyn Model>> {
    if !model.spec().tools {
        return Err(celeste_core::ModelError::BadModel {
            model: model.spec().name.clone(),
            message: "agent sessions require tool calling; use ask for text-only completions"
                .into(),
        });
    }
    Ok(model)
}

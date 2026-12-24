//! Application configuration, persisted as RON.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use celeste_agent::CompactionPolicy;
use serde::{Deserialize, Serialize};

use crate::error::{Result, ServerError};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TitleModel {
    #[default]
    Current,
    Named {
        provider: String,
        model: String,
    },
    Disabled,
}

/// A provider and model named in configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NamedModel {
    pub provider: String,
    pub model: String,
}

/// celeste's application configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Format version, for future migrations.
    pub version: u32,
    pub title_model: TitleModel,
    /// Reviews approval-gated tool calls when auto-approval is on. `None` uses
    /// the thread's current provider and model.
    pub review_model: Option<NamedModel>,
    pub compaction: CompactionPolicy,
    pub read_only_workspace: Option<PathBuf>,
    pub coding_workspace: Option<PathBuf>,
    /// Extra host directories exposed read-only in the workspace sandbox. Each
    /// directory and its `bin` subdirectory (when present) are added to PATH.
    pub sandbox_paths: Vec<PathBuf>,
    pub host_commands: BTreeMap<String, Vec<String>>,
    /// Maximum model rounds in one turn. `None` means no limit.
    pub max_turns: Option<u32>,
    /// Maximum wall-clock seconds one turn may take. `None` means no limit.
    pub max_duration: Option<u64>,
    /// Maximum number of active children per thread. Idle conversations do not count.
    #[serde(alias = "max_subagents")]
    pub max_workers: usize,
    /// Permit generic turns with `SandboxMode::Unsandboxed` to run Bash on the
    /// host. Disabled by default; calls still require approval when gated.
    pub allow_unsandboxed_turns: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            title_model: TitleModel::default(),
            review_model: None,
            compaction: CompactionPolicy::default(),
            read_only_workspace: None,
            coding_workspace: None,
            sandbox_paths: Vec::new(),
            host_commands: BTreeMap::new(),
            max_turns: None,
            max_duration: None,
            max_workers: 6,
            allow_unsandboxed_turns: false,
        }
    }
}

impl Config {
    /// File name used inside the celeste config directory.
    pub const FILE_NAME: &'static str = "config.ron";

    /// Parse a config from RON text.
    pub fn parse(text: &str) -> Result<Self> {
        Ok(ron::de::from_str(text)?)
    }

    /// Serialize the config to pretty RON text.
    pub fn to_string_pretty(&self) -> Result<String> {
        Ok(ron::ser::to_string_pretty(
            self,
            ron::ser::PrettyConfig::default(),
        )?)
    }

    /// Load a config from `path`, returning an error if it is missing or invalid.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    /// Write the config to `path`, creating parent directories if needed.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, self.to_string_pretty()?)?;
        Ok(())
    }

    /// Load the config from `config_dir`, or create the directory and a default
    /// config file when the file does not already exist.
    ///
    /// An existing but unparsable config file is reported as an error rather
    /// than silently overwritten.
    pub fn load_or_init(config_dir: &Path) -> Result<Self> {
        let path = config_dir.join(Self::FILE_NAME);
        match Self::load(&path) {
            Ok(config) => Ok(config),
            Err(ServerError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {
                let config = Self::default();
                config.save(&path)?;
                Ok(config)
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_round_trips_through_ron() {
        let config = Config::default();
        let text = config.to_string_pretty().unwrap();
        assert!(text.contains("version: 1"), "unexpected RON: {text}");
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    #[test]
    fn partial_compaction_config_inherits_policy_defaults() {
        let config =
            Config::parse("(compaction: (automatic: false, tail_tokens: Some(256)))").unwrap();
        assert_eq!(
            config.compaction,
            CompactionPolicy {
                automatic: false,
                tail_tokens: Some(256),
                ..CompactionPolicy::default()
            }
        );
    }

    #[test]
    fn compaction_threshold_must_be_a_percentage() {
        for percent in [0, 100, 255] {
            let text = format!("(compaction: (threshold_percent: Some({percent})))");
            assert!(Config::parse(&text).is_err());
        }
        let config = Config::parse("(compaction: (threshold_percent: Some(75)))").unwrap();
        assert_eq!(config.compaction.threshold_percent, Some(75));
    }

    #[test]
    fn legacy_host_bash_entries_are_ignored() {
        let config = Config::parse(r#"(host_bash: {"location": "pwd -P"})"#).unwrap();
        assert_eq!(config, Config::default());
    }

    #[test]
    fn a_review_model_can_be_named() {
        let config = Config::parse(
            r#"(review_model: Some((provider: "deepseek", model: "deepseek-flash")))"#,
        )
        .unwrap();
        assert_eq!(
            config.review_model,
            Some(NamedModel {
                provider: "deepseek".into(),
                model: "deepseek-flash".into(),
            })
        );
    }

    #[test]
    fn sandbox_paths_are_extra_read_only_toolchain_roots() {
        let config = Config::parse(r#"(sandbox_paths: ["/opt/local/toolchain"])"#).unwrap();
        assert_eq!(
            config.sandbox_paths,
            vec![PathBuf::from("/opt/local/toolchain")]
        );
        assert!(Config::default().sandbox_paths.is_empty());
    }

    #[test]
    fn turn_limits_default_to_unlimited_and_can_be_set() {
        let config = Config::default();
        assert_eq!(config.max_turns, None);
        assert_eq!(config.max_duration, None);
        let config = Config::parse("(max_turns: Some(12), max_duration: Some(30))").unwrap();
        assert_eq!(config.max_turns, Some(12));
        assert_eq!(config.max_duration, Some(30));
    }

    #[test]
    fn explicit_version_parses() {
        let config = Config::parse("(version: 2)").unwrap();
        assert_eq!(config.version, 2);
        assert_eq!(config.title_model, TitleModel::Current);
        assert_eq!(config.review_model, None);
        assert_eq!(config.compaction, CompactionPolicy::default());
        assert!(config.coding_workspace.is_none());
        assert!(config.host_commands.is_empty());
    }
}

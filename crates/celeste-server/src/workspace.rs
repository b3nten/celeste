use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use celeste_core::{ToolCall, ToolError, ToolExecutor, Toolbox};
use celeste_tools::{Read, Workspace};

use crate::{Result, Server};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Clone)]
pub(crate) struct Workspaces {
    pub legacy: WorkspaceTools,
    trusted_root: Option<PathBuf>,
    read_only_root: Option<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct WorkspaceTools {
    pub local: Arc<dyn ToolExecutor>,
    pub external: Option<Arc<ExternalFiles>>,
}

impl Workspaces {
    /// The configured legacy workspace root, when one is set. Sessions without
    /// a bound directory use this root for their tools and instructions.
    pub(crate) fn configured_root(&self) -> Option<&Path> {
        self.trusted_root
            .as_deref()
            .or(self.read_only_root.as_deref())
    }

    /// Whether a requested workspace overlaps the configured read-only root.
    /// Overlap in either direction is enough: a writable parent could modify
    /// the protected tree.
    pub(crate) fn is_read_only_root(&self, path: &Path) -> bool {
        self.read_only_root
            .as_deref()
            .is_some_and(|root| path.starts_with(root) || root.starts_with(path))
    }
}

impl WorkspaceTools {
    fn confined(tools: Toolbox) -> Self {
        Self {
            local: Arc::new(tools),
            external: None,
        }
    }
}

pub(crate) struct ExternalFiles {
    workspace: Workspace,
    config_dir: PathBuf,
    config_file: PathBuf,
    pub tools: Toolbox,
}

impl ExternalFiles {
    pub(crate) fn root(&self) -> &Path {
        self.workspace.path()
    }

    pub fn prepare(&self, call: &mut ToolCall) -> std::result::Result<bool, ToolError> {
        let arguments = &mut call.arguments;
        let path = match (arguments.get("path"), arguments.get("file_path")) {
            (Some(value), None) | (None, Some(value)) => value.as_str(),
            _ => None,
        }
        .ok_or_else(|| ToolError::invalid("expected a single file path"))?;
        let Some(target) = celeste_tools::file_scope(&self.workspace, path)? else {
            return Ok(false);
        };
        if target.starts_with(&self.config_dir) || target == self.config_file {
            return Err(ToolError::Denied(
                "server configuration and data are protected".into(),
            ));
        }
        let absolute = target
            .to_str()
            .ok_or_else(|| ToolError::invalid("invalid path encoding"))?;
        let object = arguments.as_object_mut().unwrap();
        object.remove("file_path");
        object.insert("path".into(), absolute.into());
        Ok(true)
    }
}

impl Server {
    /// Opt into directory-bound tools. An explicit legacy root applies only to
    /// unbound sessions; never fall back to it if a bound directory disappears.
    pub fn with_configured_workspace(mut self) -> Result<Self> {
        let config = self.config();
        let mut trusted_root = None;
        let mut read_only_root = None;
        let tools = match (&config.read_only_workspace, &config.coding_workspace) {
            (None, None) => WorkspaceTools::confined(Toolbox::new()),
            (Some(path), None) => {
                let workspace = self.workspace(path, false)?;
                read_only_root = Some(workspace.path().to_owned());
                self.read_only(workspace)?
            }
            (None, Some(path)) => {
                let workspace = self.workspace(path, true)?;
                trusted_root = Some(workspace.path().to_owned());
                self.coding(workspace)?
            }
            (Some(_), Some(_)) => {
                return Err(
                    invalid("choose either read_only_workspace or coding_workspace").into(),
                );
            }
        };
        self.workspaces = Some(Workspaces {
            legacy: tools,
            trusted_root,
            read_only_root,
        });
        Ok(self)
    }

    pub(crate) fn workspace(&self, path: &Path, coding: bool) -> io::Result<Workspace> {
        if !path.is_absolute() || !path.is_dir() {
            return Err(invalid("workspace must be an absolute directory"));
        }
        let workspace = Workspace::new(path)?;
        let root = workspace.path();
        let config = self.config_dir().canonicalize()?;
        if config.starts_with(root)
            || root.starts_with(&config)
            || self.config_path().canonicalize()?.starts_with(root)
        {
            return Err(invalid(
                "workspace must not overlap the server configuration or data",
            ));
        }
        if coding {
            for program in ["/usr/bin/uname", "/usr/bin/date", "/bin/date", "/bin/bash"] {
                let path = Path::new(program);
                if path.starts_with(root)
                    || (path.try_exists()? && path.canonicalize()?.starts_with(root))
                {
                    return Err(invalid("coding workspace must not contain host programs"));
                }
            }
        }
        Ok(workspace)
    }

    pub(crate) fn bound_tools(&self, directory: &Path) -> io::Result<WorkspaceTools> {
        let workspace = self.workspace(directory, true)?;
        // A stored canonical path may have been replaced by a symlink since
        // registration. Don't silently grant access to its new destination.
        if workspace.path() != directory {
            return Err(invalid("workspace directory was replaced"));
        }
        // Confinement applies to a whole tree. A writable parent would let
        // Bash modify the protected directory just as a writable child would.
        if self
            .workspaces
            .as_ref()
            .is_some_and(|roots| roots.is_read_only_root(directory))
        {
            return self.read_only(workspace);
        }
        // Reuse the pinned legacy executor for the explicitly trusted root.
        // Never rebuild host scripts from a client-selected directory.
        if let Some(roots) = &self.workspaces
            && roots.trusted_root.as_deref() == Some(directory)
        {
            return Ok(roots.legacy.clone());
        }
        self.coding(workspace)
    }

    fn read_only(&self, workspace: Workspace) -> io::Result<WorkspaceTools> {
        let mut tools = Toolbox::new()
            .with(Read::new(workspace.clone()))
            .map_err(io::Error::other)?;
        crate::skills::register(self.config_dir(), &workspace, &mut tools)
            .map_err(io::Error::other)?;
        Ok(WorkspaceTools::confined(tools))
    }

    fn coding(&self, workspace: Workspace) -> io::Result<WorkspaceTools> {
        let config = self.config();
        let sandbox = celeste_tools::Sandbox::new(workspace.path())
            .and_then(|sandbox| sandbox.with_read_paths(&config.sandbox_paths))
            .map_err(io::Error::other)?;
        #[cfg(unix)]
        if !workspace
            .matches_root(&sandbox.root_metadata().map_err(io::Error::other)?)
            .map_err(io::Error::other)?
        {
            return Err(io::Error::other("workspace root was replaced"));
        }
        let mut tools =
            celeste_tools::scoped_files(workspace.clone(), false).map_err(io::Error::other)?;
        crate::skills::register(self.config_dir(), &workspace, &mut tools)
            .map_err(io::Error::other)?;
        let mut host = None;
        let external = if config.read_only_workspace.is_none() {
            #[cfg(unix)]
            {
                host = Some(crate::host::Unsandboxed::new(&workspace)?);
            }
            Some(Arc::new(ExternalFiles {
                tools: celeste_tools::scoped_files(workspace.clone(), true)
                    .map_err(io::Error::other)?,
                workspace: workspace.clone(),
                config_dir: self.config_dir().canonicalize()?,
                config_file: self.config_path().canonicalize()?,
            }))
        } else {
            None
        };
        tools
            .insert(crate::bash::Bash::new(celeste_tools::Bash::new(sandbox), host))
            .map_err(io::Error::other)?;
        if !config.host_commands.is_empty() {
            let host = crate::host::HostInfo::new(config.host_commands.clone())?;
            tools.insert(host).map_err(io::Error::other)?;
        }
        Ok(WorkspaceTools {
            local: Arc::new(tools),
            external,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use celeste_core::{ToolCall, ToolContext};
    use serde_json::json;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn coding_is_explicit_and_cannot_rewrite_server_policy() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = tempfile::tempdir().unwrap();
        let project = project_dir.path().to_owned();
        let load = |config: Config| {
            config.save(&dir.path().join(Config::FILE_NAME)).unwrap();
            Server::load_or_init_in(dir.path())
                .unwrap()
                .with_configured_workspace()
        };
        let config = Config {
            coding_workspace: Some(project.clone()),
            ..Config::default()
        };
        let server = load(config.clone()).unwrap();
        let specs = server.workspaces.as_ref().unwrap().legacy.local.specs();
        assert_eq!(
            specs
                .iter()
                .map(|spec| spec.name.as_str())
                .collect::<Vec<_>>(),
            ["read", "write", "edit", "bash"]
        );
        assert!(
            server
                .with_executor(Arc::new(Toolbox::new()))
                .workspaces
                .is_none()
        );
        assert!(
            load(Config {
                read_only_workspace: Some(project),
                ..config
            })
            .is_err()
        );
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let storage = dir.path().join("storage");
        assert!(storage.is_dir());
        for path in [
            alias,
            storage,
            dir.path().into(),
            "/usr/bin".into(),
            "relative".into(),
        ] {
            assert!(
                load(Config {
                    coding_workspace: Some(path),
                    ..Config::default()
                })
                .is_err()
            );
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn configured_sandbox_paths_are_exposed_on_path() {
        let dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let bin = extra.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = bin.join("probe-tool");
        std::fs::write(&script, "#!/bin/sh\nprintf configured\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Config {
            coding_workspace: Some(project.path().into()),
            sandbox_paths: vec![extra.path().into()],
            ..Config::default()
        }
        .save(&dir.path().join(Config::FILE_NAME))
        .unwrap();
        let server = Server::load_or_init_in(dir.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        let tools = server.workspaces.unwrap().legacy.local;
        let call = ToolCall::new("1", "bash", json!({"command": "probe-tool"}));
        let result = tools.execute(&call, &ToolContext::default()).await;
        assert_eq!(result.text(), "configured", "{result:?}");

        Config {
            coding_workspace: Some(project.path().into()),
            sandbox_paths: vec!["relative".into()],
            ..Config::default()
        }
        .save(&dir.path().join(Config::FILE_NAME))
        .unwrap();
        assert!(
            Server::load_or_init_in(dir.path())
                .unwrap()
                .with_configured_workspace()
                .is_err()
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn unified_bash_advertises_unsandboxed_only_when_host_access_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let server = {
            Config {
                coding_workspace: Some(project.path().into()),
                ..Config::default()
            }
            .save(&dir.path().join(Config::FILE_NAME))
            .unwrap();
            Server::load_or_init_in(dir.path())
                .unwrap()
                .with_configured_workspace()
                .unwrap()
        };
        let specs = server.workspaces.as_ref().unwrap().legacy.local.specs();
        assert!(!specs.iter().any(|spec| spec.name == "unsandboxed_bash"));
        assert!(!specs.iter().any(|spec| spec.name == "host_bash"));
        let bash = specs.iter().find(|spec| spec.name == "bash").unwrap();
        assert!(bash.schema["properties"].get("unsandboxed").is_some());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn directory_bindings_cannot_upgrade_a_read_only_tree() {
        let config = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let parent = project.path().canonicalize().unwrap();
        let protected = parent.join("protected");
        let child = protected.join("child");
        let sibling = parent.join("sibling");
        std::fs::create_dir_all(&child).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        Config {
            read_only_workspace: Some(protected.clone()),
            ..Config::default()
        }
        .save(&config.path().join(Config::FILE_NAME))
        .unwrap();
        let server = Server::load_or_init_in(config.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        for path in [&parent, &protected, &child] {
            let specs = server.bound_tools(path).unwrap().local.specs();
            assert_eq!(specs.len(), 1);
            assert_eq!(specs[0].name, "read");
        }
        let tools = server.bound_tools(&sibling).unwrap();
        assert!(tools.external.is_none());
        let specs = tools.local.specs();
        assert!(specs.iter().any(|spec| spec.name == "write"));
        let bash = specs.iter().find(|spec| spec.name == "bash").unwrap();
        assert!(bash.schema["properties"].get("unsandboxed").is_none());
    }

    #[tokio::test]
    async fn workspace_is_opt_in_and_does_not_grant_parent_access() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::load_or_init_in(dir.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        assert!(
            server
                .workspaces
                .as_ref()
                .unwrap()
                .legacy
                .local
                .specs()
                .is_empty()
        );
        let project = tempfile::tempdir().unwrap();
        let root = project.path().to_owned();
        std::fs::write(root.join("notes"), "sample").unwrap();
        Config {
            read_only_workspace: Some(root),
            ..Config::default()
        }
        .save(server.config_path())
        .unwrap();
        let server = Server::load_or_init_in(dir.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        let tools = server.workspaces.unwrap().legacy.local;
        assert_eq!(tools.specs().len(), 1);
        let read = |path: &str| ToolCall::new("1", "read", json!({"path": path}));
        let ctx = ToolContext::default();
        assert!(
            tools
                .execute(&read("notes"), &ctx)
                .await
                .text()
                .contains("sample")
        );
        assert!(
            tools
                .execute(&read("../config.ron"), &ctx)
                .await
                .is_denied()
        );
    }
}

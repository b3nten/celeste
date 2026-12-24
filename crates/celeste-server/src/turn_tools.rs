//! Toolboxes for generic, one-shot server turns.
//!
//! A turn request names the tools it wants, an optional workspace and a sandbox
//! mode. This module builds only the requested tools and constrains them by the
//! same server policy that applies to bound sessions: workspaces cannot overlap
//! server configuration or data, read-only roots stay read-only, and host
//! execution requires an explicit server opt-in. The returned toolbox is a
//! plain [`Toolbox`]; it does not grant approval and callers must still route
//! calls through the server's approval policy.

use std::{io, sync::Arc};

use celeste_core::Toolbox;
use celeste_protocol::{SandboxMode, TurnRequest, TurnTool};

use crate::Server;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

fn name(tool: &TurnTool) -> &'static str {
    match tool {
        TurnTool::Read => "read",
        TurnTool::Write => "write",
        TurnTool::Edit => "edit",
        TurnTool::Bash => "bash",
        TurnTool::WebSearch => "web_search",
        TurnTool::WebFetch => "web_fetch",
    }
}

impl Server {
    pub(crate) fn turn_tools(&self, request: &TurnRequest) -> io::Result<Toolbox> {
        let mode = request.workspace.as_ref().map(|config| config.sandbox);
        let workspace = request
            .workspace
            .as_ref()
            .map(|config| self.workspace(&config.directory, true))
            .transpose()?;
        let root = || {
            workspace
                .as_ref()
                .ok_or_else(|| invalid("the requested tools require a workspace"))
        };
        let protected = workspace.as_ref().is_some_and(|workspace| {
            self.workspaces
                .as_ref()
                .is_some_and(|roots| roots.is_read_only_root(workspace.path()))
        });
        let read_only = protected || mode == Some(SandboxMode::ReadOnly);
        if read_only
            && request
                .tools
                .iter()
                .any(|t| matches!(t, TurnTool::Write | TurnTool::Edit))
        {
            return Err(denied(
                "write and edit require a writable workspace sandbox",
            ));
        }

        let files = if request
            .tools
            .iter()
            .any(|t| matches!(t, TurnTool::Read | TurnTool::Write | TurnTool::Edit))
        {
            celeste_tools::scoped_files(root()?.clone(), false).map_err(io::Error::other)?
        } else {
            Toolbox::new()
        };
        let web = if request
            .tools
            .iter()
            .any(|t| matches!(t, TurnTool::WebSearch | TurnTool::WebFetch))
        {
            let key = (self.registry.web_backend()? == "deepseek")
                .then(|| self.registry.clone() as Arc<dyn celeste_tools::web::DeepSeekKey>);
            celeste_tools::web::tools(key).map_err(io::Error::other)?
        } else {
            Toolbox::new()
        };

        let mut toolbox = Toolbox::new();
        for tool in &request.tools {
            let id = name(tool);
            if toolbox.get(id).is_some() {
                continue;
            }
            match tool {
                TurnTool::Bash => {
                    let workspace = root()?;
                    let host = mode == Some(SandboxMode::Unsandboxed);
                    if host && protected {
                        return Err(denied("unsandboxed execution is not available for a read-only workspace"));
                    }
                    if host && !self.config().allow_unsandboxed_turns {
                        return Err(denied("unsandboxed execution requires allow_unsandboxed_turns: true in server config.ron"));
                    }
                    let sandbox = celeste_tools::Sandbox::new(workspace.path())?
                        .with_read_paths(&self.config().sandbox_paths)?;
                    #[cfg(unix)]
                    if !workspace.matches_root(&sandbox.root_metadata()?)? {
                        return Err(io::Error::other("workspace root was replaced"));
                    }
                    let shell = celeste_tools::Bash::new(if read_only { sandbox.read_only() } else { sandbox });
                    let bash = if host {
                        #[cfg(unix)]
                        { crate::bash::Bash::host_only(shell, crate::host::Unsandboxed::new(workspace)?) }
                        #[cfg(not(unix))]
                        return Err(denied("unsandboxed execution requires Unix"));
                    } else {
                        crate::bash::Bash::new(shell, None)
                    };
                    toolbox.insert(bash)
                }
                _ => {
                    let source = if matches!(tool, TurnTool::WebFetch | TurnTool::WebSearch) { &web } else { &files };
                    let Some(selected) = source.get_shared(id) else {
                        // Generic web access only supports fetch, not search.
                        if *tool == TurnTool::WebSearch { continue; }
                        return Err(invalid(format!("tool {id} unavailable")));
                    };
                    toolbox.insert_shared(selected)
                }
            }.map_err(io::Error::other)?;
        }
        Ok(toolbox)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use celeste_core::{Message, Tool, ToolCall, ToolContext, ToolExecutor, ToolStatus};
    use celeste_protocol::ModelConfig;
    use serde_json::json;
    use std::path::PathBuf;

    fn server(config_value: Config) -> (Server, tempfile::TempDir) {
        let config = tempfile::tempdir().unwrap();
        config_value
            .save(&config.path().join(Config::FILE_NAME))
            .unwrap();
        let server = Server::load_or_init_in(config.path())
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        (server, config)
    }

    fn request(
        workspace: Option<PathBuf>,
        tools: Vec<TurnTool>,
        sandbox: SandboxMode,
    ) -> TurnRequest {
        let mut request = TurnRequest::new(
            ModelConfig {
                provider: "test".into(),
                model: "example".into(),
                reasoning: None,
            },
            Message::user("hello"),
        );
        request.workspace =
            workspace.map(|directory| celeste_protocol::WorkspaceConfig { directory, sandbox });
        request.tools = tools;
        request
    }

    fn names(toolbox: &Toolbox) -> Vec<String> {
        toolbox.specs().into_iter().map(|spec| spec.name).collect()
    }

    fn failure(result: io::Result<Toolbox>) -> io::Error {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }

    fn bash_tool(toolbox: &Toolbox) -> &dyn Tool {
        toolbox.get("bash").unwrap()
    }

    #[tokio::test]
    async fn only_requested_tools_are_offered_and_work_inside_the_workspace() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let (server, _config) = server(Config::default());
        let toolbox = server
            .turn_tools(&request(
                Some(root.clone()),
                vec![TurnTool::Write, TurnTool::Read, TurnTool::Read],
                SandboxMode::WorkspaceWrite,
            ))
            .unwrap();
        assert_eq!(names(&toolbox), ["write", "read"]);
        let ctx = ToolContext::default();
        let written = toolbox
            .execute(
                &ToolCall::new(
                    "1",
                    "write",
                    json!({"path": "nested/notes", "content": "sample"}),
                ),
                &ctx,
            )
            .await;
        assert_eq!(written.status, ToolStatus::Ok, "{written:?}");
        assert_eq!(
            std::fs::read_to_string(root.join("nested/notes")).unwrap(),
            "sample"
        );
        let read = toolbox
            .execute(
                &ToolCall::new("2", "read", json!({"path": root.join("nested/notes")})),
                &ctx,
            )
            .await;
        assert_eq!(read.status, ToolStatus::Ok, "{read:?}");
        assert!(read.text().contains("sample"));

        // Paths outside the workspace are rejected even when the request asks
        // for a read.
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "hidden").unwrap();
        let read = toolbox
            .execute(&ToolCall::new("3", "read", json!({"path": secret})), &ctx)
            .await;
        assert!(read.is_denied(), "{read:?}");
    }

    #[test]
    fn sensitive_server_directories_cannot_be_turn_workspaces() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().canonicalize().unwrap();
        let config = base.join("config");
        let project = base.join("project");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir(&project).unwrap();
        Config::default()
            .save(&config.join(Config::FILE_NAME))
            .unwrap();
        let service = Server::load_or_init_in(&config)
            .unwrap()
            .with_configured_workspace()
            .unwrap();
        for workspace in [config.clone(), base.clone()] {
            let error = failure(service.turn_tools(&request(
                Some(workspace),
                vec![TurnTool::Read],
                SandboxMode::ReadOnly,
            )));
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(
            service
                .turn_tools(&request(
                    Some(project),
                    vec![TurnTool::Read],
                    SandboxMode::ReadOnly,
                ))
                .is_ok()
        );
    }

    #[test]
    fn a_configured_server_root_is_never_an_implicit_turn_grant() {
        let project = tempfile::tempdir().unwrap();
        let (server, _config) = server(Config {
            coding_workspace: Some(project.path().canonicalize().unwrap()),
            ..Config::default()
        });
        for tool in [
            TurnTool::Read,
            TurnTool::Bash,
            TurnTool::Write,
            TurnTool::Edit,
        ] {
            let req = request(None, vec![tool], SandboxMode::ReadOnly);
            assert_eq!(
                failure(server.turn_tools(&req)).kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let tools = server
            .turn_tools(&request(None, vec![], SandboxMode::ReadOnly))
            .unwrap();
        assert!(tools.specs().is_empty());
    }

    #[test]
    fn workspace_is_required_for_workspace_tools_but_not_for_web_tools() {
        let (server, _config) = server(Config::default());
        assert!(matches!(
            server.turn_tools(&request(
                None,
                vec![TurnTool::Read],
                SandboxMode::ReadOnly,
            )),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
        ));
        let toolbox = server
            .turn_tools(&request(
                None,
                vec![TurnTool::WebSearch, TurnTool::WebFetch],
                SandboxMode::ReadOnly,
            ))
            .unwrap();
        assert_eq!(names(&toolbox), ["web_fetch"]);
    }

    #[test]
    fn read_only_mode_refuses_writes_and_keeps_bash_read_only() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let (server, _config) = server(Config::default());
        for tool in [TurnTool::Write, TurnTool::Edit] {
            let error = failure(server.turn_tools(&request(
                Some(root.clone()),
                vec![TurnTool::Read, tool],
                SandboxMode::ReadOnly,
            )));
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        let toolbox = server
            .turn_tools(&request(
                Some(root.clone()),
                vec![TurnTool::Read, TurnTool::Bash],
                SandboxMode::ReadOnly,
            ))
            .unwrap();
        assert_eq!(names(&toolbox), ["read", "bash"]);
        let bash = toolbox
            .specs()
            .into_iter()
            .find(|s| s.name == "bash")
            .unwrap();
        assert!(bash.schema["properties"].get("unsandboxed").is_none());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn read_only_bash_cannot_modify_the_workspace() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        std::fs::write(root.join("existing"), "sample").unwrap();
        let (server, _config) = server(Config::default());
        let toolbox = server
            .turn_tools(&request(
                Some(root.clone()),
                vec![TurnTool::Bash],
                SandboxMode::ReadOnly,
            ))
            .unwrap();
        let ctx = ToolContext::default();
        let result = toolbox
            .execute(
                &ToolCall::new(
                    "1",
                    "bash",
                    json!({"command": "printf changed > existing || printf blocked > new"}),
                ),
                &ctx,
            )
            .await;
        assert_eq!(
            std::fs::read_to_string(root.join("existing")).unwrap(),
            "sample"
        );
        assert!(!root.join("new").exists());
        assert!(!result.is_denied());
    }

    #[test]
    fn configured_read_only_roots_cannot_be_upgraded() {
        let workspace = tempfile::tempdir().unwrap();
        let parent = workspace.path().canonicalize().unwrap();
        let protected = parent.join("protected");
        std::fs::create_dir(&protected).unwrap();
        let (server, _config) = server(Config {
            read_only_workspace: Some(protected.clone()),
            ..Config::default()
        });
        for path in [protected.clone(), parent.clone()] {
            let error = failure(server.turn_tools(&request(
                Some(path.clone()),
                vec![TurnTool::Write],
                SandboxMode::WorkspaceWrite,
            )));
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let toolbox = server
                .turn_tools(&request(
                    Some(path),
                    vec![TurnTool::Read],
                    SandboxMode::WorkspaceWrite,
                ))
                .unwrap();
            assert_eq!(names(&toolbox), ["read"]);
        }
        let error = failure(server.turn_tools(&request(
            Some(protected),
            vec![TurnTool::Bash],
            SandboxMode::Unsandboxed,
        )));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_execution_requires_an_explicit_server_opt_in() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let (closed, _config) = server(Config::default());
        let error = failure(closed.turn_tools(&request(
            Some(root.clone()),
            vec![TurnTool::Bash],
            SandboxMode::Unsandboxed,
        )));
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);

        let (server, _config) = server(Config {
            allow_unsandboxed_turns: true,
            ..Config::default()
        });
        let toolbox = server
            .turn_tools(&request(
                Some(root.clone()),
                vec![TurnTool::Bash],
                SandboxMode::WorkspaceWrite,
            ))
            .unwrap();
        let bash = toolbox
            .specs()
            .into_iter()
            .find(|s| s.name == "bash")
            .unwrap();
        assert!(bash.schema["properties"].get("unsandboxed").is_none());

        let toolbox = server
            .turn_tools(&request(
                Some(root),
                vec![TurnTool::Bash],
                SandboxMode::Unsandboxed,
            ))
            .unwrap();
        let bash = toolbox
            .specs()
            .into_iter()
            .find(|s| s.name == "bash")
            .unwrap();
        assert!(bash.description.contains("host"));
        let inherited = std::env::var("PATH").unwrap();
        let result = bash_tool(&toolbox)
            .execute(
                &json!({"command": "printf '%s' \"$PATH\""}),
                &ToolContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.text, inherited);
    }
}

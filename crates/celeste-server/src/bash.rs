//! The single model-facing Bash tool. `unsandboxed: true` is a request, not a
//! permission: the gate still decides whether the host runner may be used.

use std::time::Duration;

use async_trait::async_trait;
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::Unsandboxed;

const DEFAULT_SECONDS: u64 = 120;
const MAX_SECONDS: u64 = 600;

pub(crate) struct Bash {
    sandboxed: celeste_tools::Bash,
    unsandboxed: Option<Unsandboxed>,
    host_only: bool,
}

impl Bash {
    pub(crate) fn new(sandboxed: celeste_tools::Bash, unsandboxed: Option<Unsandboxed>) -> Self {
        Self {
            sandboxed,
            unsandboxed,
            host_only: false,
        }
    }

    /// Every call runs on the host. Only the stateless turn path uses this,
    /// after the request's sandbox mode and server opt-in have been checked;
    /// the approval gate still sees the turn's sandbox mode.
    pub(crate) fn host_only(sandboxed: celeste_tools::Bash, unsandboxed: Unsandboxed) -> Self {
        Self {
            sandboxed,
            unsandboxed: Some(unsandboxed),
            host_only: true,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    timeout: Option<u64>,
    unsandboxed: Option<bool>,
}

impl Args {
    fn parse(value: &Value) -> Result<Self, ToolError> {
        let args =
            Self::deserialize(value).map_err(|error| ToolError::invalid(error.to_string()))?;
        if args.command.trim().is_empty() || args.command.contains('\0') {
            return Err(ToolError::invalid(
                "expected a nonempty command without NUL bytes",
            ));
        }
        if args
            .timeout
            .is_some_and(|seconds| !(1..=MAX_SECONDS).contains(&seconds))
        {
            return Err(ToolError::invalid(format!(
                "timeout must be 1 to {MAX_SECONDS} seconds"
            )));
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "command": {
                "type": "string",
                "minLength": 1,
                "description": "Command to run"
            },
            "timeout": {
                "type": "integer",
                "description": "Time limit in seconds",
                "minimum": 1,
                "maximum": MAX_SECONDS,
                "default": DEFAULT_SECONDS
            }
        });
        let description = if self.host_only {
            "Run Bash directly on the host with the user's OS permissions and environment \
                (network, the full home directory, toolchains and caches). Output is bounded. \
                Approval is still required and can \
                be denied. Never retry a denied command or bypass a restriction."
        } else if self.unsandboxed.is_some() {
            properties["unsandboxed"] = json!({
                "type": "boolean",
                "description": "Request running the command outside the sandbox with the user's OS permissions and environment (network, the full home directory, toolchains and caches). Approval is still required and can be denied.",
                "default": false
            });
            "Run Bash in the workspace sandbox without network access. Output is bounded. \
                Use read, write and edit for file contents. The sandbox exposes common toolchains \
                (cargo and rustc, Homebrew, Xcode/CommandLineTools when present) and the Cargo \
                registry cache read-only; credentials, the rest of the home directory, other \
                caches and network remain hidden. Set unsandboxed to true when the command needs \
                network access, package installs, writes outside the workspace or scratch, or a \
                tool missing from the sandbox; it runs with the user's environment, still requires \
                approval and can be denied. Never retry a denied command or bypass a restriction."
        } else {
            "Run Bash in the workspace sandbox without network access. Output is bounded. \
                Unsandboxed host execution is not \
                available in this workspace."
        };
        let persistence = if self.host_only {
            ""
        } else {
            " Sandboxed HOME and TMPDIR are fresh for each call. Only workspace files persist between calls."
        };
        ToolSpec {
            name: "bash".into(),
            description: format!("{description}{persistence}"),
            schema: json!({
                "type": "object",
                "properties": properties,
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, value: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args = Args::parse(value)?;
        let seconds = args.timeout.unwrap_or(DEFAULT_SECONDS);
        if self.host_only || args.unsandboxed == Some(true) {
            let Some(unsandboxed) = &self.unsandboxed else {
                return Err(ToolError::Denied(
                    "unsandboxed execution is not available in this workspace".into(),
                ));
            };
            return unsandboxed
                .run(&args.command, Duration::from_secs(seconds), ctx)
                .await;
        }
        let mut request = json!({"command": args.command});
        if let Some(timeout) = args.timeout {
            request["timeout"] = json!(timeout);
        }
        let mut output = self.sandboxed.execute(&request, ctx).await?;
        if self.unsandboxed.is_some() && !self.host_only && output.exit_code == Some(127) {
            output.text.push_str(
                "\n[command not found in the sandbox: PATH is /usr/bin:/bin plus exposed \
                 toolchain bin directories, and unexposed tools are not visible. If it exists \
                 on the host, retry with unsandboxed: true; approval is still required.]",
            );
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn tool(host: bool) -> (Bash, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let workspace = celeste_tools::Workspace::new(root.path()).unwrap();
        let sandbox = celeste_tools::Sandbox::new(workspace.path()).unwrap();
        let host = host.then(|| Unsandboxed::new(&workspace).unwrap());
        (Bash::new(celeste_tools::Bash::new(sandbox), host), root)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsandboxed_is_a_request_and_uses_the_host_when_available() {
        let (bash, _root) = tool(true);
        let spec = bash.spec();
        assert_eq!(spec.name, "bash");
        assert!(spec.schema["properties"].get("unsandboxed").is_some());
        assert!(spec.description.contains("cargo"));
        assert!(spec.description.contains("unsandboxed"));
        assert!(spec.schema["properties"].get("workdir").is_none());
        assert!(spec.schema["properties"].get("max_output_bytes").is_none());
        let ctx = ToolContext::default();

        let result = bash
            .execute(&json!({"command":"printf confined"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.text, "confined");

        let inherited = std::env::var("PATH").unwrap();
        let result = bash
            .execute(
                &json!({"command":"printf '%s' \"$PATH\"", "unsandboxed": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result.text, inherited);

        for invalid in [
            json!({"command":"true", "sandbox": false}),
            json!({"command":"true", "timeout": 0}),
            json!({"command":"true", "unsandboxed": "yes"}),
            json!({"command":"true", "unsandboxed": false, "extra": 1}),
        ] {
            assert!(bash.execute(&invalid, &ctx).await.is_err(), "{invalid}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_only_runs_every_call_on_the_host() {
        let root = tempfile::tempdir().unwrap();
        let workspace = celeste_tools::Workspace::new(root.path()).unwrap();
        let sandbox = celeste_tools::Sandbox::new(workspace.path()).unwrap();
        let host = Unsandboxed::new(&workspace).unwrap();
        let bash = Bash::host_only(celeste_tools::Bash::new(sandbox), host);
        let spec = bash.spec();
        assert!(spec.schema["properties"].get("unsandboxed").is_none());
        assert!(spec.description.contains("host"));
        let inherited = std::env::var("PATH").unwrap();
        let result = bash
            .execute(
                &json!({"command":"printf '%s' \"$PATH\""}),
                &ToolContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.text, inherited);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_missing_sandboxed_command_points_at_unsandboxed_execution() {
        let command = "celeste-test-definitely-missing-command";
        let ctx = ToolContext::default();

        let (bash, _root) = tool(true);
        let result = bash
            .execute(&json!({"command": command}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(127));
        assert!(result.text.contains("unsandboxed: true"), "{}", result.text);

        let (bash, _root) = tool(false);
        let result = bash
            .execute(&json!({"command": command}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(127));
        assert!(!result.text.contains("unsandboxed"), "{}", result.text);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsandboxed_is_omitted_and_denied_without_host_access() {
        let (bash, _root) = tool(false);
        let spec = bash.spec();
        assert_eq!(spec.name, "bash");
        assert!(spec.schema["properties"].get("unsandboxed").is_none());
        let ctx = ToolContext::default();
        assert!(spec.description.contains("not available"));
        assert!(matches!(
            bash.execute(&json!({"command":"true", "unsandboxed": true}), &ctx)
                .await,
            Err(ToolError::Denied(_))
        ));
        assert_eq!(
            bash.execute(&json!({"command":"printf sandboxed"}), &ctx)
                .await
                .unwrap()
                .text,
            "sandboxed"
        );
    }
}

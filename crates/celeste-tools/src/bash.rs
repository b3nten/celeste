use std::{io, time::Duration};

use async_trait::async_trait;
use celeste_core::{FailureKind, Tool, ToolContext, ToolError, ToolOutput, ToolSpec, Truncation};
use celeste_sandbox::Sandbox;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::schema;

const DEFAULT_SECONDS: u64 = 120;
const MAX_SECONDS: u64 = 600;
const DEFAULT_BYTES: usize = 40_000;
const MAX_BYTES: usize = 1_000_000;

#[derive(Clone)]
pub struct Bash {
    sandbox: Sandbox,
}

impl Bash {
    pub fn new(sandbox: Sandbox) -> Self {
        Self { sandbox }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    workdir: Option<String>,
    timeout: Option<u64>,
    max_output_bytes: Option<usize>,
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
        if args
            .max_output_bytes
            .is_some_and(|bytes| !(1..=MAX_BYTES).contains(&bytes))
        {
            return Err(ToolError::invalid(format!(
                "max_output_bytes must be 1 to {MAX_BYTES}"
            )));
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let properties = json!({
            "command": {
                "type": "string",
                "description": "Command to run"
            },
            "workdir": {
                "type": "string",
                "description": "Directory relative to the workspace",
                "default": "."
            },
            "timeout": {
                "type": "integer",
                "description": "Time limit in seconds",
                "minimum": 1,
                "maximum": MAX_SECONDS,
                "default": DEFAULT_SECONDS
            },
            "max_output_bytes": {
                "type": "integer",
                "description": "Maximum captured bytes",
                "minimum": 1,
                "maximum": MAX_BYTES,
                "default": DEFAULT_BYTES
            }
        });
        ToolSpec {
            name: "bash".into(),
            description: "Run Bash in the workspace sandbox without network access. \
                HOME and TMPDIR are fresh for each call. Only workspace files persist between calls. \
                Output is bounded. Use read, write and edit for file contents."
                .into(),
            schema: schema(properties, &["command"]),
        }
    }

    async fn execute(&self, value: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args = Args::parse(value)?;
        let seconds = args.timeout.unwrap_or(DEFAULT_SECONDS);
        let run = self.sandbox.run(
            &args.command,
            args.workdir.as_deref().unwrap_or("."),
            Duration::from_secs(seconds),
            args.max_output_bytes.unwrap_or(DEFAULT_BYTES),
        );
        let result = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            result = run => result,
        }
        .map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => ToolError::Timeout {
                seconds,
                output: error.to_string(),
            },
            io::ErrorKind::InvalidInput => ToolError::invalid(error.to_string()),
            io::ErrorKind::PermissionDenied => ToolError::Denied(error.to_string()),
            _ => ToolError::failed_with(FailureKind::SandboxUnavailable, error.to_string()),
        })?;
        let mut output = ToolOutput::text(result.text);
        output.exit_code = result.exit_code;
        if result.truncated {
            output.truncated = Some(Truncation {
                original_bytes: None,
                original_lines: None,
            });
            output.text.push_str("\n[output truncated]");
        }
        match result.exit_code {
            Some(0) if output.text.is_empty() => output.text.push_str("(no output)"),
            Some(0) => {}
            Some(code) => output.text.insert_str(0, &format!("[exit code {code}]\n")),
            None => output.text.insert_str(0, "[terminated by signal]\n"),
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escalation_and_invalid_limits_before_launch() {
        for extra in [
            json!({"sandbox": false, "justification": "requested"}),
            json!({"background": true}),
            json!({"timeout": 0}),
            json!({"timeout": MAX_SECONDS + 1}),
            json!({"max_output_bytes": MAX_BYTES + 1}),
            json!({"max_output_bytes": 0}),
        ] {
            let mut value = extra;
            value["command"] = json!("true");
            assert!(Args::parse(&value).is_err());
        }
        assert!(Args::parse(&json!({"command": "  "})).is_err());
        assert!(Args::parse(&json!({"command": "pwd"})).is_ok());
    }
}

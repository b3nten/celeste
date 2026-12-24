use std::{collections::BTreeMap, io, process::Stdio, time::Duration};

use async_trait::async_trait;
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

pub(crate) struct HostInfo {
    probes: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    command: String,
}

impl HostInfo {
    pub(crate) fn new(probes: BTreeMap<String, Vec<String>>) -> io::Result<Self> {
        for (name, argv) in &probes {
            let allowed = matches!(argv.as_slice(), [program, flag] if matches!(
                (program.as_str(), flag.as_str()),
                ("/usr/bin/uname", "-s" | "-m" | "-r") | ("/bin/date" | "/usr/bin/date", "-u")
            ));
            if !allowed
                || name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "host_commands accepts named uname -s/-m/-r or date -u probes only",
                ));
            }
        }
        Ok(Self { probes })
    }
}

#[async_trait]
impl Tool for HostInfo {
    fn spec(&self) -> ToolSpec {
        let commands: Vec<_> = self.probes.keys().collect();
        ToolSpec {
            name: "host_info".into(),
            description: "Run a preconfigured, read-only host probe outside the sandbox. No custom arguments.".into(),
            schema: json!({
                "type": "object",
                "properties": {"command": {"type": "string", "enum": commands}},
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let request =
            Request::deserialize(args).map_err(|err| ToolError::invalid(err.to_string()))?;
        let argv = self
            .probes
            .get(&request.command)
            .ok_or_else(|| ToolError::Denied("host command not configured".into()))?;
        let mut command = Command::new(&argv[0]);
        command
            .arg(&argv[1])
            .current_dir("/")
            // A fixed probe needs no environment, so it gets none rather than
            // the server's; unlike an unsandboxed command, nothing here is
            // user-chosen.
            .env_clear()
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let output = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(3), command.output()) => result,
        }
        .map_err(|_| ToolError::Timeout {
            seconds: 3,
            output: String::new(),
        })?
        .map_err(|err| ToolError::failed(err.to_string()))?;
        if !output.status.success() {
            return Err(ToolError::failed("host information unavailable"));
        }
        Ok(ToolOutput::text(
            String::from_utf8_lossy(&output.stdout).trim(),
        ))
    }
}

/// Runs an explicit unsandboxed Bash command at the pinned workspace root.
pub(crate) struct Unsandboxed {
    #[cfg(unix)]
    directory: std::fs::File,
}

impl Unsandboxed {
    #[cfg(unix)]
    pub(crate) fn new(workspace: &celeste_tools::Workspace) -> io::Result<Self> {
        let directory = std::fs::File::open(workspace.path())?;
        if !workspace.matches_root(&directory.metadata()?)? {
            return Err(io::Error::other("workspace directory was replaced"));
        }
        Ok(Self { directory })
    }

    #[cfg(unix)]
    pub(crate) async fn run(
        &self,
        command: &str,
        limit: Duration,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        use std::os::fd::AsRawFd;
        use tokio::io::AsyncReadExt;

        if command.trim().is_empty() || command.contains('\0') {
            return Err(ToolError::invalid(
                "expected a nonempty command without NUL bytes",
            ));
        }
        if ctx.cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let fail = |error: io::Error| ToolError::failed(error.to_string());
        let mut child = {
            let mut process = Command::new("/bin/bash");
            // This runs outside the sandbox, as the user: inherit the server's
            // environment so commands see the same toolchain and settings the
            // user had when they started it. The confined sandbox pins its own
            // minimal environment instead.
            process
                .args(["--noprofile", "--norc", "-c", "--", command])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true);
            let directory = self.directory.as_raw_fd();
            unsafe {
                process.pre_exec(move || {
                    if libc::fchdir(directory) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            process.spawn().map_err(fail)?
        };
        let _group = ProcessGroup(
            child
                .id()
                .ok_or_else(|| ToolError::failed("missing process id"))? as i32,
        );
        async fn capture(stream: impl tokio::io::AsyncRead + Unpin) -> io::Result<Vec<u8>> {
            let mut output = Vec::new();
            stream.take(40_001).read_to_end(&mut output).await?;
            if output.len() > 40_000 {
                return Err(io::Error::other("unsandboxed output limit exceeded"));
            }
            Ok(output)
        }
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let run = async { tokio::try_join!(capture(stdout), capture(stderr), child.wait()) };
        let (mut output, errors, status) = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            result = tokio::time::timeout(limit, run) => result,
        }
        .map_err(|_| ToolError::Timeout {
            seconds: limit.as_secs(),
            output: String::new(),
        })?
        .map_err(fail)?;
        output.extend(errors);
        let text = String::from_utf8_lossy(&output);
        if !status.success() {
            return Err(ToolError::failed(format!("{status}: {text}")));
        }
        Ok(ToolOutput::text(text.as_ref()))
    }

    #[cfg(not(unix))]
    pub(crate) async fn run(
        &self,
        _: &str,
        _: Duration,
        _: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Denied(
            "unsandboxed execution requires Unix".into(),
        ))
    }
}

#[cfg(unix)]
struct ProcessGroup(i32);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn unsandboxed_commands_pin_the_workspace_and_inherit_the_environment() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("project");
        std::fs::create_dir(&path).unwrap();
        let workspace = celeste_tools::Workspace::new(&path).unwrap();
        let host = Unsandboxed::new(&workspace).unwrap();
        let moved = root.path().join("original");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::create_dir(&path).unwrap();
        let ctx = ToolContext::default();
        let limit = Duration::from_secs(120);
        let output = host.run("pwd -P", limit, &ctx).await.unwrap();
        assert_eq!(
            std::path::Path::new(output.text.trim()),
            moved.canonicalize().unwrap()
        );
        let inherited = std::env::var("PATH").unwrap();
        let result = host
            .run("printf '%s' \"$PATH\"", limit, &ctx)
            .await
            .unwrap();
        assert_eq!(result.text, inherited);
        if let Ok(home) = std::env::var("HOME") {
            let result = host
                .run("printf '%s' \"$HOME\"", limit, &ctx)
                .await
                .unwrap();
            assert_eq!(result.text, home);
        }
        for invalid in ["  ", "true\0"] {
            assert!(host.run(invalid, limit, &ctx).await.is_err());
        }
        ctx.cancel.cancel();
        assert_eq!(
            host.run("true", limit, &ctx).await,
            Err(ToolError::Cancelled)
        );
    }

    #[tokio::test]
    async fn only_fixed_probes_are_accepted() {
        let ctx = ToolContext::default();
        let probes = |program: &str| {
            BTreeMap::from([("platform".into(), vec![program.into(), "-s".into()])])
        };
        assert!(HostInfo::new(probes("uname")).is_err());
        let host = HostInfo::new(probes("/usr/bin/uname")).unwrap();
        for invalid in [
            json!({"command":"other"}),
            json!({"command":"platform", "args":["-a"]}),
            json!({"command":"platform", "env":{}}),
        ] {
            assert!(host.execute(&invalid, &ctx).await.is_err());
        }
        #[cfg(unix)]
        assert!(
            !host
                .execute(&json!({"command":"platform"}), &ctx)
                .await
                .unwrap()
                .text
                .is_empty()
        );
    }
}

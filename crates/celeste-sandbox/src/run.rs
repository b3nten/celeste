use std::{io, path::Path, process::Stdio, time::Duration};

use tokio::{io::AsyncReadExt, net::unix::pipe::Receiver, process::Child};

use crate::{Output, Sandbox, platform};

struct Group {
    child: Child,
    pid: libc::pid_t,
}

impl Group {
    fn stop(&mut self) {
        if self.pid > 0 {
            unsafe { libc::kill(-self.pid, libc::SIGKILL) };
            self.pid = 0;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Sandbox {
    pub(super) async fn execute(
        &self,
        command: &str,
        workdir: &str,
        max_bytes: usize,
    ) -> io::Result<Output> {
        if Path::new(workdir).components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected workspace-relative workdir",
            ));
        }
        self.check_root()?;
        let cwd = self.root.join(workdir).canonicalize()?;
        if !cwd.starts_with(&self.root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workdir outside workspace",
            ));
        }
        if !cwd.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }

        let (mut launcher, scratch) = platform::launcher(self, &cwd, &self.access)?;
        let (reader, writer) = io::pipe()?;
        let mut pipe = Receiver::from_owned_fd(reader.into())?;
        launcher
            .env_clear()
            .env("PATH", self.access.path_env())
            .env("LC_ALL", "C")
            // Avoid inaccessible system Git files and interactive prompts or pagers.
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("HOME", platform::temp(&scratch))
            .env("TMPDIR", platform::temp(&scratch))
            .env("CARGO_HOME", platform::temp(&scratch).join(".cargo"));
        for (key, value) in &self.access.env {
            launcher.env(key, value);
        }
        launcher.args(["/bin/bash", "--noprofile", "--norc", "-c"]);
        launcher.arg(platform::BOOTSTRAP).arg("bash").arg(command);
        #[cfg(target_os = "macos")]
        platform::verify_identity(&mut launcher, self, &cwd)?;
        launcher
            .stdout(Stdio::from(writer.try_clone()?))
            .stderr(Stdio::from(writer))
            .process_group(0)
            .kill_on_drop(true);
        self.check_root()?;
        let child = launcher.spawn()?;
        drop(launcher);
        let mut group = Group {
            pid: child.id().unwrap() as libc::pid_t,
            child,
        };
        let mut capture = Capture::default();
        let mut buf = [0; 8192];
        let mut eof = false;
        let status = loop {
            tokio::select! {
                status = group.child.wait() => break status?,
                n = pipe.read(&mut buf), if !eof => {
                    let n = n?;
                    eof = n == 0;
                    capture.push(&buf[..n], max_bytes);
                }
            }
        };
        group.stop();
        tokio::time::timeout(Duration::from_millis(500), async {
            while !eof {
                let n = pipe.read(&mut buf).await?;
                eof = n == 0;
                capture.push(&buf[..n], max_bytes);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| io::Error::other("sandbox output pipe did not close"))??;
        capture.finish(status.code(), max_bytes)
    }
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    started: Option<bool>,
    truncated: bool,
}

impl Capture {
    fn push(&mut self, mut chunk: &[u8], limit: usize) {
        if self.started.is_none() && !chunk.is_empty() {
            self.started = Some(chunk[0] == 1);
            if self.started == Some(true) {
                chunk = &chunk[1..];
            }
        }
        let keep = chunk.len().min(limit - self.bytes.len());
        self.truncated |= keep < chunk.len();
        self.bytes.extend_from_slice(&chunk[..keep]);
    }

    fn finish(self, exit_code: Option<i32>, limit: usize) -> io::Result<Output> {
        let mut text = String::from_utf8_lossy(&self.bytes).into_owned();
        if self.started != Some(true) {
            return Err(io::Error::other(format!("sandbox failed to start: {text}")));
        }
        let truncated = self.truncated || text.len() > limit;
        text.truncate(text.floor_char_boundary(limit));
        Ok(Output {
            text,
            exit_code,
            truncated,
        })
    }
}

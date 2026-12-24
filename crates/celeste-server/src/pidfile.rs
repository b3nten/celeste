//! Pidfile handling: which process is the running server.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{Result, ServerError};

const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// An exclusively locked pidfile, held for as long as this value is alive.
///
/// The lock belongs to the process, not the file: a server that crashes
/// releases it, so a leftover pidfile can never look like a live server.
#[derive(Debug)]
pub struct PidFile {
    path: PathBuf,
    pid: u32,
    file: File,
}

impl PidFile {
    /// Create (or take over) `path` and record the current process id in it.
    ///
    /// Fails with [`ServerError::ServerAlreadyRunning`] when another live process
    /// already holds the file.
    pub fn acquire(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(ServerError::ServerAlreadyRunning);
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err.into()),
        }

        let pid = std::process::id();
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(pid.to_string().as_bytes())?;
        file.flush()?;

        Ok(Self { path, pid, file })
    }

    /// The pidfile's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The pid recorded in the pidfile.
    pub fn pid(&self) -> u32 {
        self.pid
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        // Remove the file while the lock is still held, so it can never be
        // seen without a corresponding lock.
        let _ = std::fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

/// Read the pid stored in `path`, if the file exists and holds one.
pub fn read_pid(path: &Path) -> Result<Option<u32>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text.trim().parse().ok()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// The pid of the live process holding the lock on `path`, if there is one.
///
/// A pidfile whose lock is free is stale: whatever process wrote it is gone.
pub fn running_pid(path: &Path) -> Result<Option<u32>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    match file.try_lock() {
        Ok(()) => Ok(None),
        Err(std::fs::TryLockError::WouldBlock) => read_pid(path),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Ask the process holding `path` to shut down, waiting for it to exit and
/// cleaning up the pidfile it leaves behind.
#[cfg(unix)]
pub fn stop(path: &Path, pid: u32) -> Result<()> {
    // SAFETY: sending a signal to a pid has no memory-safety consequences; a
    // missing process is reported through the return value.
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } == -1 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }

    let deadline = Instant::now() + STOP_TIMEOUT;
    while Instant::now() < deadline {
        if running_pid(path)?.is_none() {
            let _ = std::fs::remove_file(path);
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    Err(ServerError::StopTimeout { pid })
}

#[cfg(not(unix))]
pub fn stop(_path: &Path, _pid: u32) -> Result<()> {
    Err(ServerError::UnsupportedPlatform)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    fn temp_pid_path() -> PathBuf {
        let n = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("celeste-pidfile-test-{}-{n}.pid", std::process::id()))
    }

    #[test]
    fn acquire_records_the_current_pid() {
        let path = temp_pid_path();
        let pidfile = PidFile::acquire(&path).unwrap();

        assert_eq!(pidfile.path(), path);
        assert_eq!(pidfile.pid(), std::process::id());
        assert_eq!(read_pid(&path).unwrap(), Some(std::process::id()));
    }

    #[test]
    fn acquire_fails_while_another_process_holds_the_file() {
        let path = temp_pid_path();
        let held = PidFile::acquire(&path).unwrap();

        assert!(matches!(
            PidFile::acquire(&path),
            Err(ServerError::ServerAlreadyRunning)
        ));
        assert_eq!(running_pid(&path).unwrap(), Some(std::process::id()));

        drop(held);
    }

    #[test]
    fn drop_releases_the_lock_and_removes_the_file() {
        let path = temp_pid_path();
        let pidfile = PidFile::acquire(&path).unwrap();

        drop(pidfile);

        assert!(!path.exists());
        assert_eq!(running_pid(&path).unwrap(), None);
    }

    #[test]
    fn stale_pidfile_is_not_running_and_is_taken_over() {
        let path = temp_pid_path();
        std::fs::write(&path, "999999").unwrap();

        assert_eq!(running_pid(&path).unwrap(), None);

        let pidfile = PidFile::acquire(&path).unwrap();
        assert_eq!(read_pid(&path).unwrap(), Some(std::process::id()));

        drop(pidfile);
    }

    #[test]
    fn missing_pidfile_is_not_running() {
        let path = temp_pid_path();
        assert_eq!(running_pid(&path).unwrap(), None);
        assert_eq!(read_pid(&path).unwrap(), None);
    }
}

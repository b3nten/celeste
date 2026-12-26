use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod run;

#[derive(Clone, Debug)]
pub struct Sandbox {
    root: PathBuf,
    directory: Arc<File>,
    access: Access,
    read_only: bool,
    #[cfg(target_os = "macos")]
    cargo_home: Arc<std::sync::Mutex<Option<platform::CargoShim>>>,
}

/// Host resources made visible read-only inside the sandbox. Credentials and
/// the rest of the home directory stay hidden.
#[derive(Clone, Debug, Default)]
pub(crate) struct Access {
    /// Existing canonical paths allowed for reading and execution.
    pub(crate) read_paths: Vec<PathBuf>,
    /// Existing canonical directories added after `/usr/bin:/bin` in PATH.
    pub(crate) path_dirs: Vec<PathBuf>,
    /// Extra environment variables for visible toolchains.
    pub(crate) env: Vec<(OsString, OsString)>,
    /// Host Cargo registry and git caches mapped into the scratch Cargo home.
    pub(crate) cargo_registry: Option<PathBuf>,
    pub(crate) cargo_git: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Output {
    pub text: String,
    pub exit_code: Option<i32>,
    pub truncated: bool,
}

impl Sandbox {
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::fs::OpenOptionsExt;

            let root = path.as_ref().canonicalize()?;
            if root.parent().is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workspace cannot be /",
                ));
            }
            let directory = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&root)?;
            Ok(Self {
                root,
                directory: Arc::new(directory),
                access: Access::discover(),
                read_only: false,
                #[cfg(target_os = "macos")]
                cargo_home: Arc::new(std::sync::Mutex::new(None)),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = path;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub fn root_metadata(&self) -> io::Result<fs::Metadata> {
        self.directory.metadata()
    }

    /// Make the workspace read-only inside the sandbox while keeping scratch
    /// space (`HOME`, `TMPDIR`) writable.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Expose additional host directories read-only inside the sandbox. Each
    /// directory and its `bin` subdirectory (when present) become executable;
    /// `bin` (or the directory itself when it has no `bin`) is added to PATH.
    pub fn with_read_paths(mut self, paths: &[PathBuf]) -> io::Result<Self> {
        for path in paths {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("sandbox path must be absolute: {}", path.display()),
                ));
            }
            let canonical = path.canonicalize().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("sandbox path {}: {error}", path.display()),
                )
            })?;
            if is_forbidden_read_path(&canonical) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("sandbox path is too broad: {}", path.display()),
                ));
            }
            if canonical.is_dir() {
                self.access.add_read(canonical.clone());
                let bin = canonical.join("bin");
                let path_dir = if bin.is_dir() {
                    let bin = bin.canonicalize()?;
                    self.access.add_read(bin.clone());
                    bin
                } else {
                    canonical
                };
                self.access.add_path(path_dir);
            } else if canonical.is_file() {
                self.access.add_read(canonical);
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "sandbox path is not a file or directory: {}",
                        path.display()
                    ),
                ));
            }
        }
        Ok(self)
    }

    pub async fn run(
        &self,
        command: &str,
        workdir: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Output> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if timeout.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if timeout > Duration::from_secs(600) || max_bytes > 1_000_000 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "sandbox limits exceed 600 seconds or 1000000 bytes",
                ));
            }
            tokio::time::timeout(timeout, self.execute(command, workdir, max_bytes))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "sandbox command timed out"))?
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (command, workdir, timeout, max_bytes);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn check_root(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let expected = self.directory.metadata()?;
        let current = fs::symlink_metadata(&self.root)?;
        if self.root.canonicalize()? != self.root
            || current.dev() != expected.dev()
            || current.ino() != expected.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workspace was replaced",
            ));
        }
        Ok(())
    }
}

impl Access {
    fn discover() -> Self {
        let mut access = Self::default();
        let home = env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);

        let cargo_home = env::var_os("CARGO_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".cargo")));
        if let Some(cargo_home) = cargo_home {
            if let Some(bin) = canonical_dir(cargo_home.join("bin")) {
                access.add_read(bin.clone());
                access.add_path(bin);
            }
            if let Some(registry) = canonical_dir(cargo_home.join("registry")) {
                access.add_read(registry.clone());
                access.cargo_registry = Some(registry);
            }
            if let Some(git) = canonical_dir(cargo_home.join("git")) {
                access.add_read(git.clone());
                access.cargo_git = Some(git);
            }
        }

        let rustup_home = env::var_os("RUSTUP_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".rustup")));
        if let Some(rustup_home) = rustup_home.and_then(canonical_dir) {
            access.add_read(rustup_home.clone());
            access.set_env("RUSTUP_HOME", rustup_home.into_os_string());
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        platform::discover(&mut access);
        access
    }

    fn add_read(&mut self, path: PathBuf) {
        if self.read_paths.iter().any(|known| path.starts_with(known)) {
            return;
        }
        self.read_paths.retain(|known| !known.starts_with(&path));
        self.read_paths.push(path);
    }

    fn add_path(&mut self, path: PathBuf) {
        if !self.path_dirs.contains(&path) {
            self.path_dirs.push(path);
        }
    }

    fn set_env(&mut self, key: &str, value: impl Into<OsString>) {
        self.env.push((OsString::from(key), value.into()));
    }

    pub(crate) fn allow_dir(&mut self, path: impl AsRef<Path>) -> Option<PathBuf> {
        let path = canonical_dir(path)?;
        self.add_read(path.clone());
        Some(path)
    }

    pub(crate) fn allow_bin(&mut self, path: impl AsRef<Path>) -> Option<PathBuf> {
        let path = canonical_dir(path)?;
        self.add_read(path.clone());
        self.add_path(path.clone());
        Some(path)
    }

    fn path_env(&self) -> OsString {
        let mut dirs: Vec<&OsStr> = vec![OsStr::new("/usr/bin"), OsStr::new("/bin")];
        dirs.extend(self.path_dirs.iter().map(|path| path.as_os_str()));
        env::join_paths(dirs).unwrap_or_else(|_| OsString::from("/usr/bin:/bin"))
    }
}

fn canonical_dir(path: impl AsRef<Path>) -> Option<PathBuf> {
    let path = path.as_ref().canonicalize().ok()?;
    path.is_dir().then_some(path)
}

fn is_forbidden_read_path(canonical: &Path) -> bool {
    if canonical.parent().is_none() {
        return true;
    }
    const FORBIDDEN: &[&str] = &[
        "/tmp",
        "/private/tmp",
        "/etc",
        "/private/etc",
        "/Users",
        "/home",
        "/var",
        "/private/var",
        "/dev",
        "/proc",
        "/sys",
        "/root",
    ];
    if FORBIDDEN.iter().any(|root| canonical == Path::new(root)) {
        return true;
    }
    if let Some(home) = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .and_then(|value| PathBuf::from(value).canonicalize().ok())
        && canonical == home
    {
        return true;
    }
    false
}

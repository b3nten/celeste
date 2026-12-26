use std::{
    io,
    path::{Component, Path, PathBuf},
};

use celeste_core::ToolError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Relative,
    Internal,
    External,
}

#[derive(Clone, Debug)]
pub struct Workspace {
    path: PathBuf,
    scope: Scope,
    #[cfg(unix)]
    root: std::sync::Arc<std::fs::File>,
}

impl Workspace {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn scoped(mut self, external: bool) -> Self {
        self.scope = if external {
            Scope::External
        } else {
            Scope::Internal
        };
        self
    }

    pub(crate) fn path_description(&self) -> &'static str {
        match self.scope {
            Scope::Relative => "Path to the file, relative to the workspace root",
            _ => {
                "Absolute path or path relative to the workspace root. Access outside the workspace requires approval."
            }
        }
    }

    pub fn write(&self, path: &str, contents: &str) -> Result<(), ToolError> {
        self.write_file(path, contents).map(|_| ())
    }

    #[cfg(unix)]
    pub fn matches_root(&self, other: &std::fs::Metadata) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;

        let pinned = self.root.metadata()?;
        Ok((pinned.dev(), pinned.ino()) == (other.dev(), other.ino()))
    }
}

fn absolute_path(workspace: &Workspace, path: &str) -> Result<PathBuf, ToolError> {
    if path.contains('\0')
        || path.ends_with('/')
        || path.ends_with("/.")
        || Path::new(path).file_name().is_none()
    {
        return Err(ToolError::invalid("expected a file path"));
    }
    let mut absolute = workspace.path.clone();
    for part in Path::new(path).components() {
        match part {
            Component::RootDir => absolute = PathBuf::from("/"),
            Component::CurDir => (),
            Component::ParentDir => {
                absolute.pop();
            }
            Component::Normal(name) => absolute.push(name),
            Component::Prefix(_) => return Err(ToolError::invalid("unsupported path prefix")),
        }
    }
    Ok(absolute)
}

pub fn file_scope(workspace: &Workspace, path: &str) -> Result<Option<PathBuf>, ToolError> {
    let absolute = absolute_path(workspace, path)?;
    Ok((!absolute.starts_with(workspace.path())).then_some(absolute))
}

#[cfg(not(unix))]
impl Workspace {
    pub fn new(_: impl AsRef<Path>) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub fn read(&self, _: &str) -> Result<String, ToolError> {
        Err(ToolError::Denied(
            "restricted workspaces are unsupported".into(),
        ))
    }

    pub fn read_bytes(&self, _: &str) -> Result<Vec<u8>, ToolError> {
        Err(ToolError::Denied(
            "restricted workspaces are unsupported".into(),
        ))
    }

    pub(crate) fn read_bytes_limited(&self, _: &str, _: u64) -> Result<Vec<u8>, ToolError> {
        Err(ToolError::Denied(
            "restricted workspaces are unsupported".into(),
        ))
    }

    pub(crate) fn write_file(&self, _: &str, _: &str) -> Result<PathBuf, ToolError> {
        Err(ToolError::Denied(
            "restricted workspaces are unsupported".into(),
        ))
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use celeste_core::FailureKind;
    use std::{
        ffi::{CStr, CString},
        fs::File,
        hash::{BuildHasher, RandomState},
        io::{Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{ffi::OsStrExt, fs::MetadataExt},
        },
    };

    pub(super) const READ_LIMIT: u64 = 64 * 1024 * 1024;
    const DIRECTORY: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY;

    fn open_at(parent: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_int,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn directory(parent: &File, name: &CStr, create: bool) -> io::Result<File> {
        match open_at(parent, name, DIRECTORY) {
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                }
                open_at(parent, name, DIRECTORY)
            }
            result => result,
        }
    }

    fn failure(path: &str, e: io::Error) -> ToolError {
        let message = format!("{path}: {e}");
        if matches!(
            e.raw_os_error(),
            Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK)
        ) {
            return ToolError::Denied(message);
        }
        let kind = match e.kind() {
            io::ErrorKind::NotFound => FailureKind::NotFound,
            io::ErrorKind::PermissionDenied => FailureKind::PermissionDenied,
            io::ErrorKind::IsADirectory => FailureKind::IsADirectory,
            _ => FailureKind::Other,
        };
        ToolError::failed_with(kind, message)
    }

    fn check_file(path: &str, mode: libc::mode_t, single_link: bool) -> Result<(), ToolError> {
        match mode & libc::S_IFMT {
            libc::S_IFREG if single_link => Ok(()),
            libc::S_IFDIR => Err(ToolError::failed_with(
                FailureKind::IsADirectory,
                format!("{path}: is a directory"),
            )),
            _ => Err(ToolError::Denied(format!(
                "{path}: only regular files without links are allowed"
            ))),
        }
    }

    impl Workspace {
        pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
            use std::os::unix::fs::OpenOptionsExt;

            let path = path.as_ref().canonicalize()?;
            let system = std::fs::metadata("/")?;
            if path.parent().is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workspace cannot be the filesystem root",
                ));
            }
            let root = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            let meta = root.metadata()?;
            if (meta.dev(), meta.ino()) == (system.dev(), system.ino()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workspace cannot be the filesystem root",
                ));
            }
            let current = std::fs::symlink_metadata(&path)?;
            if path.canonicalize()? != path
                || (current.dev(), current.ino()) != (meta.dev(), meta.ino())
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "workspace was replaced",
                ));
            }
            Ok(Self {
                path,
                scope: Scope::Relative,
                root: root.into(),
            })
        }

        fn resolve(&self, path: &str, create: bool) -> Result<(File, CString, PathBuf), ToolError> {
            if Path::new(path) == Path::new(".") {
                return Err(failure(path, io::ErrorKind::IsADirectory.into()));
            }
            if self.scope == Scope::Relative
                && Path::new(path)
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(ToolError::Denied(format!(
                    "{path}: expected a relative workspace path without '..'"
                )));
            }
            let absolute = absolute_path(self, path)?;
            let (root, relative) = match (self.scope, absolute.strip_prefix(&self.path)) {
                (Scope::Relative | Scope::Internal, Ok(relative)) => {
                    (self.root.try_clone(), relative)
                }
                (Scope::External, Err(_)) => (File::open("/"), absolute.as_path()),
                _ => {
                    return Err(ToolError::Denied(format!(
                        "{path}: outside the allowed file scope"
                    )));
                }
            };
            let mut parent = root.map_err(|e| failure(path, e))?;
            let mut parts = relative.components();
            let Some(Component::Normal(leaf)) = parts.next_back() else {
                return Err(failure(path, io::ErrorKind::IsADirectory.into()));
            };
            let name = CString::new(leaf.as_bytes()).unwrap();
            for part in parts {
                if let Component::Normal(component) = part {
                    let component = CString::new(component.as_bytes()).unwrap();
                    parent =
                        directory(&parent, &component, create).map_err(|e| failure(path, e))?;
                    if self.scope == Scope::External
                        && parent
                            .metadata()
                            .and_then(|meta| self.matches_root(&meta))
                            .map_err(|e| failure(path, e))?
                    {
                        return Err(ToolError::Denied(format!("{path}: entered the workspace")));
                    }
                }
            }
            Ok((parent, name, absolute))
        }

        pub fn read(&self, path: &str) -> Result<String, ToolError> {
            let bytes = self.read_bytes_limited(path, READ_LIMIT)?;
            String::from_utf8(bytes)
                .map_err(|_| ToolError::failed(format!("{path}: not valid UTF-8")))
        }

        pub fn read_bytes(&self, path: &str) -> Result<Vec<u8>, ToolError> {
            self.read_bytes_limited(path, READ_LIMIT)
        }

        pub(crate) fn read_bytes_limited(
            &self,
            path: &str,
            limit: u64,
        ) -> Result<Vec<u8>, ToolError> {
            let (parent, name, _) = self.resolve(path, false)?;
            if self.scope == Scope::External && file_mode(path, &parent, &name)?.is_none() {
                return Err(failure(path, io::ErrorKind::NotFound.into()));
            }
            let file = open_at(
                &parent,
                &name,
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
            )
            .map_err(|e| failure(path, e))?;
            let meta = file.metadata().map_err(|e| failure(path, e))?;
            check_file(path, meta.mode() as libc::mode_t, meta.nlink() == 1)?;
            let mio = limit.div_ceil(1024 * 1024);
            let too_large =
                || ToolError::failed(format!("{path}: exceeds the {mio} MiB read limit"));
            if meta.len() > limit {
                return Err(too_large());
            }
            let mut bytes = Vec::new();
            file.take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|e| failure(path, e))?;
            if bytes.len() as u64 > limit {
                return Err(too_large());
            }
            Ok(bytes)
        }

        pub(crate) fn write_file(&self, path: &str, contents: &str) -> Result<PathBuf, ToolError> {
            if self.scope != Scope::Relative && contents.len() > crate::text::EDIT_BYTES {
                return Err(ToolError::failed(format!(
                    "{path}: exceeds the 64 MiB write limit"
                )));
            }
            let (parent, name, absolute) = self.resolve(path, true)?;
            let mode = file_mode(path, &parent, &name)?;
            replace(&parent, &name, contents, mode).map_err(|e| failure(path, e))?;
            Ok(absolute)
        }
    }

    fn file_mode(
        path: &str,
        parent: &File,
        name: &CStr,
    ) -> Result<Option<libc::mode_t>, ToolError> {
        let mut stat = std::mem::MaybeUninit::uninit();
        if unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(failure(path, e));
        }
        let stat = unsafe { stat.assume_init() };
        check_file(path, stat.st_mode, stat.st_nlink == 1)?;
        Ok(Some(stat.st_mode & 0o777))
    }

    fn replace(
        parent: &File,
        name: &CStr,
        contents: &str,
        mode: Option<libc::mode_t>,
    ) -> io::Result<()> {
        let fd = parent.as_raw_fd();
        let random = RandomState::new();
        for attempt in 0..32 {
            let temp =
                CString::new(format!(".celeste-{:016x}.tmp", random.hash_one(attempt))).unwrap();
            if temp.as_c_str() == name {
                continue;
            }
            let mut file =
                match open_at(parent, &temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    result => result?,
                };
            let result = file.write_all(contents.as_bytes()).and_then(|()| {
                if let Some(mode) = mode
                    && unsafe { libc::fchmod(file.as_raw_fd(), mode) } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if unsafe { libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr()) } < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
            if result.is_err() {
                unsafe { libc::unlinkat(fd, temp.as_ptr(), 0) };
            }
            return result;
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn fixture() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let workspace = Workspace::new(root).unwrap();
        (dir, workspace)
    }

    fn assert_denied(workspace: &Workspace, path: &str) {
        assert!(matches!(workspace.read(path), Err(ToolError::Denied(_))));
        assert!(matches!(
            workspace.write(path, "changed"),
            Err(ToolError::Denied(_))
        ));
    }

    #[test]
    fn creates_parents_and_replaces_the_file_atomically() {
        use std::io::Read;
        let (_dir, workspace) = fixture();
        workspace.write("./nested/dir/file", "old").unwrap();
        let mut original = fs::File::open(workspace.path().join("nested/dir/file")).unwrap();
        workspace.clone().write("nested/dir/file", "new").unwrap();
        let mut previous = String::new();
        original.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, "old");
        assert_eq!(workspace.read("nested/dir/file").unwrap(), "new");
        assert_eq!(
            fs::read_dir(workspace.path().join("nested/dir"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn preserves_executable_mode_without_privileged_bits() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, workspace) = fixture();
        let file = workspace.path().join("script");
        workspace.write("script", "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o4751)).unwrap();
        workspace.write("script", "new").unwrap();
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o7777,
            0o751
        );
    }

    #[test]
    fn rejects_escapes_before_creating_any_directories() {
        let (_dir, workspace) = fixture();
        assert!(Workspace::new("/").is_err());
        assert!(Workspace::new("/../").is_err());
        for path in ["/absolute", "../file", "dir/../file", "dir/../../file"] {
            assert_denied(&workspace, path);
        }
        for path in ["", ".", "dir/file\0", "dir/", "dir/."] {
            assert!(workspace.write(path, "bad").is_err());
        }
        assert!(!workspace.path().join("dir").exists());
    }

    #[test]
    fn refuses_symlinks_and_hard_links() {
        let (dir, workspace) = fixture();
        let outside = dir.path().join("outside");
        fs::write(&outside, "original").unwrap();
        symlink(dir.path(), workspace.path().join("link")).unwrap();
        symlink(&outside, workspace.path().join("leaf")).unwrap();
        symlink("missing", workspace.path().join("dangling")).unwrap();
        fs::hard_link(&outside, workspace.path().join("hard")).unwrap();
        assert_eq!(
            Workspace::new(workspace.path().join("link/root"))
                .unwrap()
                .path(),
            workspace.path()
        );
        for path in ["link/outside", "link/new/file", "leaf", "dangling", "hard"] {
            assert_denied(&workspace, path);
        }
        assert!(!dir.path().join("new").exists());
        assert_eq!(fs::read_to_string(outside).unwrap(), "original");
    }

    #[test]
    fn replacing_root_path_does_not_redirect_operations() {
        let (dir, workspace) = fixture();
        workspace.write("file", "original").unwrap();
        let moved = dir.path().join("moved");
        fs::rename(workspace.path(), &moved).unwrap();
        symlink(dir.path(), workspace.path()).unwrap();
        assert!(
            workspace
                .matches_root(&fs::metadata(&moved).unwrap())
                .unwrap()
        );
        assert!(
            !workspace
                .matches_root(&fs::metadata(workspace.path()).unwrap())
                .unwrap()
        );
        let internal = workspace.clone().scoped(false);
        let external = workspace.clone().scoped(true);
        let absolute = workspace.path().join("file");
        assert_eq!(
            internal.read(absolute.to_str().unwrap()).unwrap(),
            "original"
        );
        assert_denied(&external, "../moved/file");
        assert_denied(&external, "../moved/new/file");
        assert!(!moved.join("new").exists());
        assert_eq!(workspace.read("file").unwrap(), "original");
        workspace.write("file", "updated").unwrap();
        assert_eq!(fs::read_to_string(moved.join("file")).unwrap(), "updated");
        assert!(!dir.path().join("file").exists());
    }

    #[test]
    fn external_files_retain_size_and_regular_file_restrictions() {
        let (dir, workspace) = fixture();
        let external = workspace.scoped(true);
        fs::File::create(dir.path().join("large"))
            .unwrap()
            .set_len(unix::READ_LIMIT + 1)
            .unwrap();
        assert!(
            external
                .read("../large")
                .unwrap_err()
                .to_string()
                .contains("64 MiB")
        );
        assert!(
            external
                .write("../new/out", &"x".repeat(crate::text::EDIT_BYTES + 1))
                .is_err()
        );
        assert!(!dir.path().join("new").exists());
        fs::write(dir.path().join("binary"), [0xff]).unwrap();
        assert!(external.read("../binary").is_err());
        let _listener = std::os::unix::net::UnixListener::bind(dir.path().join("socket")).unwrap();
        assert_denied(&external, "../socket");
        fs::create_dir(dir.path().join("directory")).unwrap();
        assert!(external.read("../directory").is_err());
        assert!(external.write("../directory", "bad").is_err());
    }

    #[test]
    fn rejects_large_non_utf8_and_non_regular_files() {
        let (_dir, workspace) = fixture();
        fs::File::create(workspace.path().join("large"))
            .unwrap()
            .set_len(unix::READ_LIMIT + 1)
            .unwrap();
        fs::write(workspace.path().join("binary"), [0xff]).unwrap();
        fs::create_dir(workspace.path().join("dir")).unwrap();
        assert!(
            workspace
                .read("large")
                .unwrap_err()
                .to_string()
                .contains("64 MiB")
        );
        assert!(workspace.read("binary").is_err());
        assert!(workspace.read("dir").is_err());
        assert!(workspace.write("dir", "bad").is_err());
    }
}

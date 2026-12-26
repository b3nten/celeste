use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
};

use tempfile::TempDir;
use tokio::process::Command;

use crate::{Access, Sandbox};

pub const BOOTSTRAP: &str = r#"
[[ $(/usr/bin/stat -f '%d:%i' "$2") == "$3" && $(pwd -P) == "$4" ]] || exit 125
printf '\001'; exec /bin/bash --noprofile --norc -c -- "$1"
"#;

pub fn discover(access: &mut Access) {
    for root in ["/opt/homebrew", "/usr/local"] {
        if let Some(root) = access.allow_dir(root) {
            let _ = access.allow_bin(root.join("bin"));
        }
    }
    let _ = access.allow_dir("/usr/include");
    let developer = std::env::var_os("DEVELOPER_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .and_then(|path| access.allow_dir(path))
        .or_else(|| access.allow_dir("/Library/Developer/CommandLineTools"))
        .or_else(|| access.allow_dir("/Applications/Xcode.app/Contents/Developer"));
    if let Some(developer) = developer {
        let _ = access.allow_bin(developer.join("usr/bin"));
        access.set_env("DEVELOPER_DIR", developer.into_os_string());
    }
}

pub fn verify_identity(cmd: &mut Command, sandbox: &Sandbox, cwd: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = sandbox.root_metadata()?;
    cmd.arg(&sandbox.root)
        .arg(format!("{}:{}", metadata.dev(), metadata.ino()))
        .arg(cwd);
    Ok(())
}

const PROFILE_START: &str = r#"
(version 1)
(deny default)
(allow process-exec process-fork sysctl-read)
(allow signal (target same-sandbox))
(allow process-info* (target same-sandbox))
(deny syscall-unix (syscall-number SYS_setsid SYS_setpgid SYS_socket))
(allow file-read* file-map-executable
    (literal "/")
    (subpath "/bin")
    (subpath "/usr/bin")
    (subpath "/usr/lib")
    (subpath "/usr/share")
    (subpath "/System/Library")
    (subpath "/private/etc/ssl")
    (literal "/private/etc/localtime")
    (literal "/private/var/select/sh" "/private/var/db/xcode_select_link")
    (literal "/dev/zero" "/dev/random" "/dev/urandom" "/dev/fd")
"#;

const PROFILE_WRITABLE_END: &str = r#"(allow file-read* file-write-data (literal "/dev/null") (subpath "/dev/fd"))
(allow file-read* file-write* file-map-executable
    (subpath (param "WORKSPACE"))
    (subpath (param "SCRATCH")))
"#;

const PROFILE_READ_ONLY_END: &str = r#"(allow file-read* file-write-data (literal "/dev/null") (subpath "/dev/fd"))
(allow file-read* file-map-executable
    (subpath (param "WORKSPACE")))
(allow file-read* file-write* file-map-executable
    (subpath (param "SCRATCH")))
(deny file-link file-clone)
"#;

const PROFILE_END: &str = r#"(deny file-write-unlink (literal (param "WORKSPACE")) (literal (param "SCRATCH")))
"#;

const SYSTEM_METADATA_TARGETS: &[&str] = &[
    "/System/Library",
    "/private/etc/ssl",
    "/private/etc/localtime",
    "/private/var/select/sh",
    "/private/var/db/xcode_select_link",
    "/dev/fd",
];

#[derive(Debug)]
pub(crate) struct CargoShim {
    _dir: TempDir,
    path: PathBuf,
}

pub struct Scratch {
    _dir: TempDir,
    home: PathBuf,
    tmp: PathBuf,
    cargo_home: PathBuf,
}

pub fn home(scratch: &Scratch) -> &Path {
    &scratch.home
}

pub fn temp(scratch: &Scratch) -> &Path {
    &scratch.tmp
}

pub fn cargo_home(scratch: &Scratch) -> &Path {
    &scratch.cargo_home
}

fn parameter(key: &str, path: &Path) -> OsString {
    let mut value = OsString::from(key);
    value.push(path);
    value
}

fn ensure_cargo_shim(sandbox: &Sandbox, access: &Access) -> io::Result<Option<PathBuf>> {
    if access.cargo_registry.is_none() && access.cargo_git.is_none() {
        return Ok(None);
    }
    let mut guard = sandbox
        .cargo_home
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(shim) = guard.as_ref() {
        return Ok(Some(shim.path.clone()));
    }
    let dir = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/private/tmp")?;
    for (name, source) in [
        ("registry", &access.cargo_registry),
        ("git", &access.cargo_git),
    ] {
        if let Some(source) = source {
            std::os::unix::fs::symlink(source, dir.path().join(name))?;
        }
    }
    let path = dir.path().canonicalize()?;
    *guard = Some(CargoShim {
        _dir: dir,
        path: path.clone(),
    });
    Ok(Some(path))
}

pub fn launcher(sandbox: &Sandbox, cwd: &Path, access: &Access) -> io::Result<(Command, Scratch)> {
    use std::os::unix::fs::DirBuilderExt;

    let scratch = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/private/tmp")?;
    let home = scratch.path().join("home");
    let tmp = scratch.path().join("tmp");
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&home)?;
    builder.create(&tmp)?;

    let cargo_shim = ensure_cargo_shim(sandbox, access)?;
    let cargo_home = cargo_shim
        .clone()
        .unwrap_or_else(|| scratch.path().join(".cargo"));

    let mut read_paths: Vec<&Path> = access.read_paths.iter().map(PathBuf::as_path).collect();
    if let Some(shim) = cargo_shim.as_deref() {
        read_paths.push(shim);
    }

    let mut ancestors: Vec<PathBuf> = Vec::new();
    let mut bases = vec![sandbox.root.as_path(), scratch.path()];
    bases.extend(read_paths.iter().copied());
    bases.extend(SYSTEM_METADATA_TARGETS.iter().map(Path::new));
    for base in bases {
        for ancestor in base.ancestors().skip(1) {
            if ancestor.parent().is_none() {
                break;
            }
            if !ancestors.iter().any(|known| known == ancestor) {
                ancestors.push(ancestor.to_path_buf());
            }
        }
    }

    let mut profile = String::from(PROFILE_START);
    for index in 0..read_paths.len() {
        profile.push_str(&format!(
            "    (subpath (param \"READ{index}\"))\n    (literal (param \"READ{index}\"))\n"
        ));
    }
    profile.push_str(
        ")\n(allow file-read-metadata\n    (literal \"/\")\n    (literal (param \"WORKSPACE\"))\n    (literal (param \"SCRATCH\"))\n",
    );
    for index in 0..ancestors.len() {
        profile.push_str(&format!("    (literal (param \"ANCESTOR{index}\"))\n"));
    }
    profile.push_str(")\n");
    profile.push_str(if sandbox.read_only {
        PROFILE_READ_ONLY_END
    } else {
        PROFILE_WRITABLE_END
    });
    profile.push_str(PROFILE_END);

    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D")
        .arg(parameter("WORKSPACE=", &sandbox.root))
        .arg("-D")
        .arg(parameter("SCRATCH=", scratch.path()));
    for (index, path) in read_paths.iter().enumerate() {
        cmd.arg("-D").arg(parameter(&format!("READ{index}="), path));
    }
    for (index, path) in ancestors.iter().enumerate() {
        cmd.arg("-D")
            .arg(parameter(&format!("ANCESTOR{index}="), path));
    }
    cmd.arg("-p")
        .arg(&profile)
        .current_dir(cwd)
        .stdin(Stdio::null());

    let mut max_fd: libc::c_int = 0;
    let mut len = size_of_val(&max_fd);
    unsafe {
        if libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut max_fd).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        cmd.pre_exec(move || {
            for fd in 3..max_fd {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                    && *libc::__error() != libc::EBADF
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok((
        cmd,
        Scratch {
            _dir: scratch,
            home,
            tmp,
            cargo_home,
        },
    ))
}

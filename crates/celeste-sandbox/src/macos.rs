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
(deny syscall-unix (syscall-number SYS_setsid SYS_setpgid SYS_socket))
(allow file-read* file-map-executable
    (literal "/")
    (subpath "/bin")
    (subpath "/usr/bin")
    (subpath "/usr/lib")
    (subpath "/usr/share")
    (subpath "/System/Library")
    (subpath "/private/etc/ssl")
    (literal "/private/var/select/sh" "/private/var/db/xcode_select_link")
    (literal "/dev/zero" "/dev/random" "/dev/urandom")
"#;

const PROFILE_WRITABLE_END: &str = r#"(allow file-read* file-write-data (literal "/dev/null"))
(allow file-read* file-write* file-map-executable
    (subpath (param "WORKSPACE"))
    (subpath (param "SCRATCH")))
"#;

const PROFILE_READ_ONLY_END: &str = r#"(allow file-read* file-write-data (literal "/dev/null"))
(allow file-read* file-map-executable
    (subpath (param "WORKSPACE")))
(allow file-read* file-write* file-map-executable
    (subpath (param "SCRATCH")))
"#;

const PROFILE_END: &str = r#"(deny file-write-unlink (literal (param "WORKSPACE")) (literal (param "SCRATCH")))
"#;

pub fn temp(dir: &TempDir) -> &Path {
    dir.path()
}

fn parameter(key: &str, path: &Path) -> OsString {
    let mut value = OsString::from(key);
    value.push(path);
    value
}

pub fn launcher(sandbox: &Sandbox, cwd: &Path, access: &Access) -> io::Result<(Command, TempDir)> {
    let scratch = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/private/tmp")?;
    let cargo = scratch.path().join(".cargo");
    fs::create_dir_all(&cargo)?;
    for (name, source) in [
        ("registry", &access.cargo_registry),
        ("git", &access.cargo_git),
    ] {
        if let Some(source) = source {
            std::os::unix::fs::symlink(source, cargo.join(name))?;
        }
    }

    let mut ancestors: Vec<PathBuf> = Vec::new();
    let mut bases = vec![sandbox.root.as_path(), scratch.path()];
    bases.extend(access.read_paths.iter().map(PathBuf::as_path));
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
    for index in 0..access.read_paths.len() {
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
    for (index, path) in access.read_paths.iter().enumerate() {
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
    Ok((cmd, scratch))
}

use std::{
    fs::File,
    io::{self, Seek, Write},
    os::fd::AsRawFd,
    path::Path,
    process::Stdio,
};

use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
use tokio::process::Command;

use crate::{Access, Sandbox};

pub const BOOTSTRAP: &str = r#"printf '\001'; exec /bin/bash --noprofile --norc -c -- "$1""#;

pub fn discover(access: &mut Access) {
    if let Some(root) = access.allow_dir("/home/linuxbrew/.linuxbrew") {
        let _ = access.allow_bin(root.join("bin"));
    }
    let _ = access.allow_bin("/usr/local/bin");
}

pub fn home(_: &File) -> &Path {
    Path::new("/tmp/home")
}

pub fn temp(_: &File) -> &Path {
    Path::new("/tmp/tmp")
}

pub fn cargo_home(_: &File) -> &Path {
    Path::new("/tmp/.cargo")
}

fn find_bwrap() -> &'static str {
    const CANDIDATES: &[&str] = &[
        "/usr/bin/bwrap",
        "/run/current-system/sw/bin/bwrap",
        "/usr/local/bin/bwrap",
    ];
    CANDIDATES
        .iter()
        .copied()
        .find(|path| Path::new(path).is_file())
        .unwrap_or("/usr/bin/bwrap")
}

fn network_filter() -> io::Result<File> {
    let denied = [
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_io_uring_setup,
    ];
    #[cfg(target_arch = "x86_64")]
    let denied = denied.into_iter().chain(denied.map(|nr| nr | 0x4000_0000));
    let filter = SeccompFilter::new(
        denied.into_iter().map(|nr| (nr, vec![])).collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH
            .try_into()
            .map_err(io::Error::other)?,
    )
    .map_err(io::Error::other)?;
    let program: BpfProgram = filter.try_into().map_err(io::Error::other)?;
    let mut file = tempfile::tempfile_in("/tmp")?;
    for insn in program {
        file.write_all(&insn.code.to_ne_bytes())?;
        file.write_all(&[insn.jt, insn.jf])?;
        file.write_all(&insn.k.to_ne_bytes())?;
    }
    file.rewind()?;
    Ok(file)
}

fn already_bound(path: &Path) -> bool {
    [
        "/usr",
        "/bin",
        "/lib",
        "/lib64",
        "/etc/ld.so.cache",
        "/etc/alternatives",
        "/etc/localtime",
        "/etc/ssl/certs",
    ]
    .iter()
    .any(|base| path.starts_with(base))
}

pub fn launcher(sandbox: &Sandbox, cwd: &Path, access: &Access) -> io::Result<(Command, File)> {
    let filter = network_filter()?;
    let filter_fd = filter.as_raw_fd();
    let root_fd = sandbox.directory.as_raw_fd();
    if root_fd < 3 || filter_fd < 3 {
        return Err(io::Error::other("missing standard descriptors"));
    }
    let relative = cwd.strip_prefix(&sandbox.root).map_err(io::Error::other)?;
    let mut cmd = Command::new(find_bwrap());
    cmd.current_dir("/").stdin(Stdio::null()).args([
        "--unshare-user",
        "--disable-userns",
        "--unshare-pid",
        "--as-pid-1",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-uts",
        "--new-session",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/bin",
        "/bin",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
        "--ro-bind-try",
        "/etc/alternatives",
        "/etc/alternatives",
        "--ro-bind-try",
        "/etc/localtime",
        "/etc/localtime",
        "--ro-bind-try",
        "/etc/ssl/certs",
        "/etc/ssl/certs",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--perms",
        "0700",
        "--tmpfs",
        "/tmp",
        "--perms",
        "0700",
        "--dir",
        "/tmp/home",
        "--perms",
        "0700",
        "--dir",
        "/tmp/tmp",
    ]);
    for path in &access.read_paths {
        if path.starts_with(&sandbox.root) || already_bound(path) {
            continue;
        }
        cmd.arg("--ro-bind").arg(path).arg(path);
    }
    if access.cargo_registry.is_some() || access.cargo_git.is_some() {
        cmd.args(["--dir", "/tmp/.cargo"]);
        if let Some(registry) = &access.cargo_registry {
            cmd.arg("--ro-bind")
                .arg(registry)
                .arg("/tmp/.cargo/registry");
        }
        if let Some(git) = &access.cargo_git {
            cmd.arg("--ro-bind").arg(git).arg("/tmp/.cargo/git");
        }
    }
    cmd.arg(if sandbox.read_only {
        "--ro-bind-fd"
    } else {
        "--bind-fd"
    })
    .arg(&root_fd.to_string())
    .arg("/workspace");
    cmd.arg("--remount-ro")
        .arg("/")
        .arg("--seccomp")
        .arg(&filter_fd.to_string())
        .arg("--chdir")
        .arg(Path::new("/workspace").join(relative))
        .arg("--");
    unsafe {
        cmd.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
                || libc::fcntl(root_fd, libc::F_SETFD, 0) != 0
                || libc::fcntl(filter_fd, libc::F_SETFD, 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((cmd, filter))
}

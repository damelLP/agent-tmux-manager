//! Unlike seats, channels do not get the host root read-only. Start with bwrap's empty root and
//! restore just the system runtime and individually approved channel mounts.

use super::{arg, link_chain, overlaps, pin_with_id, Args, Kind, Mount};
use crate::{check_grant_location, ChannelSpec, PreparedChannel, SandboxError};
use atm_core::paths::Paths;
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const SYSTEM_DIRS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32",
];
const SYSTEM_FILES: &[&str] = &[
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/host.conf",
    "/etc/gai.conf",
    "/etc/localtime",
    "/etc/ld.so.cache",
    "/etc/ssl/openssl.cnf",
    "/etc/ssl/cert.pem",
    "/etc/pki/tls/cert.pem",
];
const CERT_DIRS: &[&str] = &[
    "/etc/ssl/certs",
    "/etc/pki/tls/certs",
    "/etc/pki/ca-trust/extracted",
    "/etc/ca-certificates/extracted",
];
const BOX_STATE: &str = "/run/atm-channel";

pub(crate) fn check_channel_folder_location(
    folder: &Path,
    home: &Path,
    paths: &Paths,
) -> Result<(), SandboxError> {
    if !folder.is_absolute() {
        return Err(forbidden(folder, "channel folder must be absolute"));
    }
    if folder.as_os_str().as_encoded_bytes().contains(&0)
        || folder.components().any(|part| part == Component::ParentDir)
        || folder.components().collect::<PathBuf>().as_os_str() != folder.as_os_str()
    {
        return Err(forbidden(
            folder,
            "channel folder must be canonical (no NUL or parent steps)",
        ));
    }
    check_grant_location(folder, home, paths)?;
    if reserved(folder) {
        return Err(forbidden(
            folder,
            "channel folder overlaps the box's system paths",
        ));
    }
    if fs::canonicalize(paths.run()).is_ok_and(|run| overlaps(&run, folder)) {
        return Err(forbidden(
            folder,
            "channel folder overlaps the daemon's socket folder",
        ));
    }
    Ok(())
}

fn reserved(path: &Path) -> bool {
    SYSTEM_DIRS
        .iter()
        .chain(&["/etc", "/dev", "/proc", "/sys", "/run"])
        .any(|root| overlaps(path, Path::new(root)))
}

pub(crate) fn prepare_channel(spec: &ChannelSpec<'_>) -> Result<PreparedChannel, SandboxError> {
    let folder = spec.folder;
    check_channel_folder_location(folder, spec.host_home, spec.paths)?;
    let dir = fs::canonicalize(folder).map_err(|err| SandboxError::MissingDir {
        path: folder.to_path_buf(),
        why: err.to_string(),
    })?;
    if dir.as_os_str() != folder.as_os_str() {
        return Err(forbidden(
            folder,
            "channel folder must not contain symlinks",
        ));
    }
    let mut a = Args(vec![arg(spec.bwrap_program)?]);
    a.flags(&[
        "--die-with-parent",
        "--new-session",
        "--unshare-user",
        "--disable-userns",
        "--unshare-pid",
        "--unshare-ipc",
    ]);
    let mut fds = Vec::new();
    let mut pinned = HashMap::new();
    for (kind, dst) in [
        (Kind::Dev, "/dev"),
        (Kind::Proc, "/proc"),
        (Kind::Tmpfs, "/tmp"),
    ] {
        a.mount(&Mount::same(kind, dst), &mut fds, &mut pinned)?;
    }
    // Mount real system directories read-only and recreate merged-/usr aliases, never mounting
    // a symlink's directory target at an unrelated system path.
    for dst in SYSTEM_DIRS.iter().map(Path::new) {
        let Some(src) = optional_source(dst)? else {
            continue;
        };
        if src != dst && src.starts_with("/usr") {
            a.mount(&Mount::new(Kind::Symlink, &src, dst), &mut fds, &mut pinned)?;
        } else if src == dst && !overlaps(&src, spec.host_home) && !overlaps(&src, &spec.paths.root)
        {
            fds.push(bind(&mut a, Kind::RoBindFd, &src, dst, Metadata::is_dir)?);
        } else {
            return Err(forbidden(dst, "unexpected system directory location"));
        }
    }
    for dst in SYSTEM_FILES.iter().map(Path::new) {
        if let Some(src) = optional_source(dst)? {
            fds.push(bind(&mut a, Kind::RoBindFd, &src, dst, Metadata::is_file)?);
        }
    }
    for dst in CERT_DIRS.iter().map(Path::new) {
        if let Some(src) = optional_source(dst)? {
            if !(src.starts_with("/etc") || src.starts_with("/usr"))
                || overlaps(&src, spec.host_home)
                || overlaps(&src, &spec.paths.root)
            {
                return Err(forbidden(
                    dst,
                    "unexpected system certificate folder location",
                ));
            }
            fds.push(bind(&mut a, Kind::RoBindFd, &src, dst, Metadata::is_dir)?);
        }
    }
    let writable = bind(&mut a, Kind::BindFd, &dir, &dir, Metadata::is_dir)?;
    let folder = File::from(
        writable
            .try_clone()
            .map_err(|e| SandboxError::io(&dir, e))?,
    );
    fds.push(writable);
    mount_executable(&mut a, &mut fds, spec.command, &dir)?;
    if spec.atm_bin != spec.command {
        mount_executable(&mut a, &mut fds, spec.atm_bin, &dir)?;
    }

    let box_paths = Paths::at(BOX_STATE);
    let socket = spec.paths.socket();
    let src = fs::canonicalize(&socket).map_err(|e| SandboxError::io(&socket, e))?;
    fds.push(bind(
        &mut a,
        Kind::RoBindFd,
        &src,
        &box_paths.socket(),
        |m| m.file_type().is_socket(),
    )?);
    // A channel may be configured only in the legacy channels.toml, with no shared config.
    let config = spec.paths.config();
    if let Some(src) = optional_source(&config)? {
        fds.push(bind(
            &mut a,
            Kind::RoBindFd,
            &src,
            &box_paths.config(),
            Metadata::is_file,
        )?);
    }

    a.path("--remount-ro", Path::new("/"))?;
    a.path("--chdir", &dir)?;
    a.flags(&["--clearenv"]);
    a.env("HOME", arg(&dir)?);
    a.env("ATM_SOCKET", arg(&box_paths.socket())?);
    // atm resolves the socket from ATM_CORE_HOME; bridges also read config.toml there.
    a.env("ATM_CORE_HOME", BOX_STATE.into());
    let bin_dir = spec
        .atm_bin
        .parent()
        .ok_or_else(|| forbidden(spec.atm_bin, "expected a file"))?;
    let path = std::env::join_paths([
        bin_dir,
        Path::new("/usr/local/bin"),
        Path::new("/usr/bin"),
        Path::new("/bin"),
    ])
    .map_err(|e| forbidden(bin_dir, e.to_string()))?;
    a.env("PATH", arg(Path::new(&path))?);
    a.env("LANG", "C.UTF-8".into());
    a.flags(&["--"]);
    a.0.push(arg(spec.command)?);
    a.0.extend(spec.args.iter().cloned());
    Ok(PreparedChannel {
        argv: a.0,
        fds,
        folder,
    })
}

fn mount_executable(
    a: &mut Args,
    fds: &mut Vec<OwnedFd>,
    bin: &Path,
    dir: &Path,
) -> Result<(), SandboxError> {
    if !bin.is_absolute() || bin.components().any(|part| part == Component::ParentDir) {
        return Err(forbidden(
            bin,
            "channel executable must be absolute with no parent steps",
        ));
    }
    let chain = link_chain(bin)?;
    if std::iter::once(bin)
        .chain(chain.link_paths())
        .chain([chain.target.as_path()])
        .any(|path| overlaps(dir, path))
    {
        return Err(forbidden(
            bin,
            "channel executables must be outside its writable folder",
        ));
    }
    let system = |path: &Path| SYSTEM_DIRS.iter().any(|dir| path.starts_with(dir));
    if system(bin) && system(&chain.target) {
        // Already visible with its symlinks intact in the system mounts above.
        return Ok(());
    }
    if reserved(bin) {
        return Err(forbidden(
            bin,
            "channel executable overlaps the box's system paths",
        ));
    }
    fds.push(bind(a, Kind::RoBindFd, &chain.target, bin, |m| {
        m.is_file() && m.permissions().mode() & 0o111 != 0
    })?);
    Ok(())
}

fn bind(
    a: &mut Args,
    kind: Kind,
    src: &Path,
    dst: &Path,
    valid: impl FnOnce(&Metadata) -> bool,
) -> Result<OwnedFd, SandboxError> {
    let (fd, _) = pin_with_id(src)?;
    let file = File::from(fd);
    if !valid(&file.metadata().map_err(|e| SandboxError::io(src, e))?) {
        return Err(forbidden(
            src,
            "unexpected type or permissions for a channel mount",
        ));
    }
    let fd = OwnedFd::from(file);
    a.bind_fd(kind, dst, &fd)?;
    Ok(fd)
}

fn optional_source(path: &Path) -> Result<Option<PathBuf>, SandboxError> {
    match fs::canonicalize(path) {
        Ok(real) => Ok(Some(real)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(SandboxError::io(path, e)),
    }
}

fn forbidden(path: &Path, why: impl Into<String>) -> SandboxError {
    SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: why.into(),
    }
}

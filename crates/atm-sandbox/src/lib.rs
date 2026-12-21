//! Boxes one agent in `bwrap`: validates paths, prepares the harness login mount and scratch folder, and returns the
//! `bwrap` command line plus the canonical grants. Shares policy types with `atm-core`.

use atm_core::id::{AgentId, SeatName};
use atm_core::paths::Paths;
pub use atm_core::sandbox::{EffectiveGrants, HarnessKind, SandboxConfig, WatchLock};
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

mod bwrap;
mod git;
mod grants;
mod harness;
mod paths;
pub use bwrap::BOX_IMAGES;
pub use grants::check_login_grants;
pub use harness::default_auth_dir;
pub use paths::{
    check_choices_login_dir, check_grant_dir, check_grant_location, check_login_dir,
    ChoicesLoginRoot,
};

/// Resolve the whole authorization list without preparing or mounting unused accounts.
pub fn login_list(
    cfg: &SandboxConfig,
    home: &Path,
    paths: &Paths,
) -> Result<Option<Vec<PathBuf>>, SandboxError> {
    let Some(list) = &cfg.logins else {
        return Ok(None);
    };
    if list.is_empty() || cfg.auth_dir.is_some() {
        return Err(SandboxError::BadLogins(
            "use a nonempty login list or auth_dir, not both",
        ));
    }
    let mut dirs = Vec::new();
    for raw in list {
        let dir = check_login_dir(raw, home, paths)?;
        if dirs
            .iter()
            .any(|p: &PathBuf| p.starts_with(&dir) || dir.starts_with(p))
        {
            return Err(SandboxError::BadLogins(
                "duplicate or overlapping login folders",
            ));
        }
        dirs.push(dir);
    }
    Ok(Some(dirs))
}

/// A seat's files mounted into its agent's box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatMounts {
    /// seat.toml, responsibilities.md, assigned skill dirs, seat-runtime.
    pub ro_paths: Vec<PathBuf>,
    /// seats/<name>/notes, seats/<name>/skills, seats/<name>/soul.md.
    pub rw_paths: Vec<PathBuf>,
    /// Hide the owner's personal skills, plugins, extensions, rules, instruction files and MCP files from the seat:
    /// empty read-only folders or empty-form files, inside auth_dir and (for agy) in `~/.gemini/config/`.
    pub mask_harness_personal: bool,
    /// Config root for the Pi memory plugin under this seat's notes. An env default, not a mount.
    pub pi_memory_home: Option<PathBuf>,
    /// `(source, destination)`: a seat's generated file or skill folder (a `ro_paths`-style source under `<state>`)
    /// mounted read-only at an absolute place under home in the box, such as the harness's MCP file. It wins over a
    /// mask around it or the empty-form file it replaces (chief note for i8, 3 Dec).
    pub overlays: Vec<(PathBuf, PathBuf)>,
}

pub struct SandboxSpec {
    /// `/usr/bin/bwrap` (or a test stand-in).
    pub bwrap_program: PathBuf,
    /// Canonical host `$HOME`.
    pub host_home: PathBuf,
    /// The daemon's settings and state locations. State is masked before mounting allowed folders within it.
    pub paths: Paths,
    /// `<state>/run` (must exist).
    pub state_run: PathBuf,
    /// `<state>/agents/<id>/scratch`.
    pub scratch_dir: PathBuf,
    /// This run's image inbox, a direct child of `<state>/messages/images`.
    pub image_inbox: Option<PathBuf>,
    /// Full path to this daemon's `atm` binary.
    pub atm_bin: PathBuf,
    pub harness: HarnessKind,
    /// Resolved path to the harness binary on the host.
    pub harness_bin: PathBuf,
    /// Working directory.
    pub dir: PathBuf,
    /// Runs INSIDE `bwrap` before `harness_argv`.
    pub wrapper: Vec<String>,
    /// Program + flags from the adapter.
    pub harness_argv: Vec<String>,
    pub manage: bool,
    pub config: SandboxConfig,
    /// Other login roots known to the daemon. Not granted or masked by this list, but never added as packages.
    pub known_logins: Vec<PathBuf>,
    /// Canonical inherited or unselected logins to mask, also protected from package mounts.
    pub login_masks: Vec<PathBuf>,
    /// Run identity for trace attribution, not part of the configured environment grants.
    pub agent: Option<(AgentId, Option<SeatName>)>,
    /// The seat's mounts; for a throwaway, only `mask_harness_personal`, or `None` when it sees the owner's personal
    /// setup.
    pub seat: Option<SeatMounts>,
}

/// A seat's plain-command box. Only the daemon's run directory and the seat's notes and skills
/// are mounted from state.
pub struct CheckSpec {
    /// The daemon's bubblewrap binary.
    pub bwrap_program: PathBuf,
    /// Canonical host `$HOME`.
    pub host_home: PathBuf,
    pub paths: Paths,
    /// Full path to this daemon's `atm` binary.
    pub atm_bin: PathBuf,
    pub seat: SeatName,
    pub dir: PathBuf,
    pub config: SandboxConfig,
    /// Other login roots known to the daemon, in addition to the seat's configured logins and
    /// the harness defaults. Checks never mount their contents, even if a seat has folder grants.
    pub known_logins: Vec<PathBuf>,
    /// A single command string passed verbatim to `/bin/sh -c`.
    pub command: String,
}

/// A channel has no harness or login mounts. Only its own folder is written on the host.
pub struct ChannelSpec<'a> {
    pub bwrap_program: &'a Path,
    pub host_home: &'a Path,
    pub paths: &'a Paths,
    pub atm_bin: &'a Path,
    pub folder: &'a Path,
    pub command: &'a Path,
    pub args: &'a [String],
}

pub struct PreparedChannel {
    pub argv: Vec<String>,
    /// Passed only to bwrap, as with [`PreparedSandbox::fds`].
    pub fds: Vec<OwnedFd>,
    /// The same directory mounted writable in the box, for daemon-side attachment opens.
    pub folder: std::fs::File,
}

/// Checks the channel folder's configured location without requiring it to exist. Launch setup
/// separately verifies it is a real directory at that exact path and pins it for the box.
pub fn check_channel_folder_location(
    folder: &Path,
    home: &Path,
    paths: &Paths,
) -> Result<(), SandboxError> {
    bwrap::check_channel_folder_location(folder, home, paths)
}

pub fn prepare_channel(spec: &ChannelSpec<'_>) -> Result<PreparedChannel, SandboxError> {
    bwrap::prepare_channel(spec)
}

pub struct PreparedSandbox {
    /// `bwrap_program` first, ready for the launcher's `Spec.argv`.
    pub argv: Vec<String>,
    /// Canonical working directory.
    pub dir: PathBuf,
    pub grants: EffectiveGrants,
    /// The descriptors `argv` names in `--bind-fd` / `--ro-bind-fd` (mounted objects) and `--ro-bind-data` (pipes
    /// holding a file's text, read once), close-on-exec and numbered 3 or above. Whoever runs `argv` clears
    /// close-on-exec on them in the child it runs `argv` in, and closes its own copies once `bwrap` has started; `bwrap`
    /// closes its copies before it runs the box. So a prepared box runs once.
    pub fds: Vec<OwnedFd>,
    /// Host paths whose box mount points sit below a host bind (writable or read-only) and must
    /// stay attached while the box runs.
    pub watch_locks: Vec<WatchLock>,
}

/// A start checked without writing anything on the host: its grants can be bounded before [`Resolved::prepare`] makes
/// placeholders in host folders.
pub struct Resolved<'a> {
    spec: &'a SandboxSpec,
    checked: bwrap::Checked,
}

impl Resolved<'_> {
    /// The canonical grants the box will get.
    pub fn grants(&self) -> &EffectiveGrants {
        &self.checked.grants
    }

    /// Makes the placeholders and scratch folder, opens the mount descriptors and builds the `bwrap` command line.
    pub fn prepare(self) -> Result<PreparedSandbox, SandboxError> {
        bwrap::prepare(&bwrap::BoxSpec::from(self.spec), self.checked)
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    #[error("invalid sandbox logins: {0}")]
    BadLogins(&'static str),
    #[error("cannot box an agent: atm state {0}")]
    AgentState(&'static str),
    #[error("missing folder {path}: {why}")]
    MissingDir { path: PathBuf, why: String },
    #[error("missing binary {path}: {why}")]
    MissingBinary { path: PathBuf, why: String },
    #[error("forbidden mount path {path}: {why}")]
    ForbiddenPath { path: PathBuf, why: String },
    #[error("invalid git identity '{0}': expected 'Name <email>'")]
    BadGitIdentity(String),
    #[error("reserved environment variable '{0}' cannot be set in [sandbox].env")]
    ReservedEnv(String),
    #[error("privilege escalation refused: {0}")]
    Escalation(&'static str),
    #[error("privilege escalation refused: readable path {} is outside caller's grants", .0.display())]
    ReadGrantEscalation(PathBuf),
    #[error("privilege escalation refused: writable path {} is outside caller's writable grants", .0.display())]
    WriteGrantEscalation(PathBuf),
    /// A manager's preview must not display login paths; the original failure is for the daemon log.
    #[error("privilege escalation refused: seat login grants could not be verified")]
    SeatLoginPreview(#[source] Box<Self>),
    #[error("sandbox setup failed for {path}: {why}")]
    Io {
        path: PathBuf,
        why: String,
        errno: Option<i32>,
    },
    /// A path-free diagnosis attached at a check-specific validation step.
    #[error("{reason}")]
    CheckSetup {
        reason: &'static str,
        #[source]
        cause: Box<Self>,
    },
}

impl SandboxError {
    fn io(path: &Path, err: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            why: err.to_string(),
            errno: err.raw_os_error(),
        }
    }
}

/// A check setup failure. Its display text omits paths and values (some login masks come from
/// other seats); its cause is for the daemon's log only.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct CheckSetupError {
    reason: &'static str,
    #[source]
    cause: SandboxError,
}

impl CheckSetupError {
    /// Full error, potentially containing private paths. Do not send it to the seat.
    pub fn cause(&self) -> &SandboxError {
        &self.cause
    }
}

impl From<SandboxError> for CheckSetupError {
    fn from(err: SandboxError) -> Self {
        let reason = match &err {
            SandboxError::BadLogins(reason) | SandboxError::CheckSetup { reason, .. } => *reason,
            SandboxError::MissingDir { .. } => "a required folder is missing or inaccessible",
            SandboxError::MissingBinary { .. } => {
                "a required executable is missing or inaccessible"
            }
            SandboxError::ForbiddenPath { .. } | SandboxError::AgentState(_) => {
                "a path is not allowed in the check box"
            }
            SandboxError::BadGitIdentity(_) => "the seat's Git identity is invalid",
            SandboxError::ReservedEnv(_) => "the seat's environment has a reserved or invalid key",
            SandboxError::Escalation(_)
            | SandboxError::ReadGrantEscalation(_)
            | SandboxError::WriteGrantEscalation(_)
            | SandboxError::SeatLoginPreview(_) => "the check box would exceed the seat's grants",
            SandboxError::Io { .. } => "could not prepare the check box's mounts or scratch folder",
        };
        let cause = match err {
            SandboxError::CheckSetup { cause, .. } => *cause,
            other => other,
        };
        let reason = if matches!(
            cause,
            SandboxError::Io {
                errno: Some(libc::EMFILE | libc::ENFILE),
                ..
            }
        ) {
            "too many open files"
        } else {
            reason
        };
        Self { reason, cause }
    }
}

/// Checks and canonicalizes paths and works out the grants, writing nothing.
pub fn resolve(spec: &SandboxSpec) -> Result<Resolved<'_>, SandboxError> {
    Ok(Resolved {
        spec,
        checked: bwrap::resolve(&bwrap::BoxSpec::from(spec), |err| err)?,
    })
}

/// Checks a saved start without creating mounts or placeholders. The daemon-generated settings
/// may live in private scratch outside state; nothing returned here can be used to launch a box.
pub fn preflight_seat(spec: &SandboxSpec, preview_runtime: &Path) -> Result<(), SandboxError> {
    bwrap::preflight(spec, preview_runtime)
}

/// Projects grants for a seat manager without exposing paths from login validation failures.
/// The original login error is available to the daemon for logging only.
pub fn preview_seat_grants(spec: &SandboxSpec) -> Result<EffectiveGrants, SandboxError> {
    bwrap::resolve(&bwrap::BoxSpec::from(spec), |err| {
        SandboxError::SeatLoginPreview(Box::new(err))
    })
    .map(|checked| checked.grants)
}

/// [`resolve`], then [`Resolved::prepare`]: for a start no manager bounds.
pub fn prepare(spec: &SandboxSpec) -> Result<PreparedSandbox, SandboxError> {
    resolve(spec)?.prepare()
}

/// Prepares a check with no harness, credentials, or daemon socket. Run it with stdin closed
/// and stdout/stderr piped; mount descriptor inheritance is the same as for [`prepare`].
pub fn prepare_check(spec: &CheckSpec) -> Result<PreparedSandbox, CheckSetupError> {
    let spec = bwrap::BoxSpec::from(spec);
    bwrap::prepare(&spec, bwrap::resolve(&spec, |err| err)?).map_err(Into::into)
}

/// Refuses a child start that would get more than its managing parent already has.
pub fn check_subgrant(
    parent: &EffectiveGrants,
    child: &EffectiveGrants,
) -> Result<(), SandboxError> {
    grants::check_subgrant(parent, child)
}

/// Whether the target's capabilities fit the caller's, irrespective of the operation's manage requirement.
pub fn check_bounds(parent: &EffectiveGrants, child: &EffectiveGrants) -> Result<(), SandboxError> {
    grants::check_bounds(parent, child)
}

/// Removes an agent's scratch folder; a folder that is already gone is fine.
pub fn clean_scratch(scratch_dir: &Path) -> std::io::Result<()> {
    bwrap::clean_scratch(scratch_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn check_setup_reports_fd_exhaustion_without_the_private_path() {
        let path = Path::new("/fixture/private-mount");
        let cause = SandboxError::io(path, io::Error::from_raw_os_error(libc::EMFILE));
        let err = CheckSetupError::from(SandboxError::CheckSetup {
            reason: "a required mount could not be prepared for the check",
            cause: Box::new(cause),
        });
        assert_eq!(err.to_string(), "too many open files");
        assert!(err.cause().to_string().contains("/fixture/private-mount"));
        assert!(matches!(
            err.cause(),
            SandboxError::Io {
                errno: Some(libc::EMFILE),
                ..
            }
        ));
    }

    #[test]
    fn sandbox_config_defaults_and_round_trip() {
        let config: SandboxConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config, SandboxConfig::default());
        assert!(config.ro.is_empty() && config.rw.is_empty() && config.env.is_empty());
        assert!(!config.offline);
        assert_eq!(config.auth_dir, None);
        assert_eq!(config.git, None);
        assert!(!config.personal);

        let full = SandboxConfig {
            ro: vec!["/ro".into()],
            rw: vec!["~/rw".into()],
            auth_dir: Some("~/.claude".into()),
            logins: None,
            offline: true,
            git: Some("Chief <chief@local>".into()),
            env: BTreeMap::from([("K".into(), "V".into())]),
            personal: true,
        };
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(serde_json::from_str::<SandboxConfig>(&json).unwrap(), full);

        assert!(serde_json::from_str::<SandboxConfig>(r#"{"rww": []}"#).is_err());
    }

    #[test]
    fn harness_kind_serde() {
        for (kind, name) in [
            (HarnessKind::Claude, "claude"),
            (HarnessKind::Pi, "pi"),
            (HarnessKind::Codex, "codex"),
            (HarnessKind::Agy, "agy"),
            (HarnessKind::Freehand, "freehand"),
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            assert_eq!(serde_json::from_str::<HarnessKind>(&json).unwrap(), kind);
        }
    }
}

//! Scratch prep/cleanup and the exact `bwrap` argv builder (Task s5); every grant, lock and pin mounted by descriptor
//! (Task s10).
//!
//! Captured: bubblewrap 0.13.1 on Linux 7.3, 2026-12-02 — mount arguments take effect in `argv` order, a later mount
//! covering an earlier one at or above the same path, and `--chdir` must follow the mount of its folder.
//!
//! Every box on one harness shares its `auth_dir`, and a grant may sit inside another box's writable folder, so a
//! checked path can be swapped for a link before `bwrap` mounts it. Each such mount therefore goes through
//! `--bind-fd` / `--ro-bind-fd` on an `O_PATH` descriptor opened and checked here: `bwrap` mounts the object checked,
//! whatever has been renamed or linked in its place since.
//! Captured: bubblewrap 0.13.1, 2026-12-02 — `--bind-fd` / `--ro-bind-fd` mount an `O_PATH | O_NOFOLLOW` descriptor's
//! object after its path was renamed away and replaced, and `bwrap` closes those descriptors before it runs the box.

use crate::git::{backing_git_dirs, protect_git, worktree_siblings};
use crate::grants::{validate_env, validate_git_identity};
use crate::harness::{
    boxed_login, default_auth_dir, default_auth_path, mount_login, prepare_harness, SHARED_PI_LOGIN,
};
use crate::paths::{
    check_grant_dir, check_interpreter_dir, check_login_dir, check_package_dir, inspect_link_chain,
    interpreter_dir, link_chain, overlaps, package_dir, venv_root, LinkChain, TOOL_TREES,
};
use crate::{
    CheckSpec, EffectiveGrants, HarnessKind, PreparedSandbox, SandboxConfig, SandboxError,
    SandboxSpec, WatchLock,
};
use atm_core::paths::Paths;
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

mod channel;
pub(crate) use channel::{check_channel_folder_location, prepare_channel};

const SYSTEM_RUN: &str = "/run";
/// Where the scratch folder appears inside the box.
const BOX_SCRATCH: &str = "/var/tmp";
const SCRATCH_DIRS: [&str; 3] = ["tmp", "cargo-home/registry", "cargo-home/git"];
const CHECK_SCRATCH_BYTES: usize = 256 * 1024 * 1024;

/// Where the daemon puts the images delivered to this run, read-only in the box.
pub const BOX_IMAGES: &str = "/var/tmp/atm-images";

/// Common inputs for both kinds of box. Harness-only inputs never enter a check.
pub(crate) struct BoxSpec<'a> {
    bwrap_program: &'a Path,
    host_home: &'a Path,
    paths: &'a Paths,
    atm_bin: &'a Path,
    dir: &'a Path,
    config: &'a SandboxConfig,
    run: Run<'a>,
    /// Generated settings for a read-only preflight. Never set for an actual launch.
    preview_runtime: Option<&'a Path>,
}

#[derive(Clone, Copy)]
enum Run<'a> {
    Agent(&'a SandboxSpec),
    Check(&'a CheckSpec),
}

impl<'a> From<&'a SandboxSpec> for BoxSpec<'a> {
    fn from(spec: &'a SandboxSpec) -> Self {
        Self {
            bwrap_program: &spec.bwrap_program,
            host_home: &spec.host_home,
            paths: &spec.paths,
            atm_bin: &spec.atm_bin,
            dir: &spec.dir,
            config: &spec.config,
            run: Run::Agent(spec),
            preview_runtime: None,
        }
    }
}

impl<'a> From<&'a CheckSpec> for BoxSpec<'a> {
    fn from(spec: &'a CheckSpec) -> Self {
        Self {
            bwrap_program: &spec.bwrap_program,
            host_home: &spec.host_home,
            paths: &spec.paths,
            atm_bin: &spec.atm_bin,
            dir: &spec.dir,
            config: &spec.config,
            run: Run::Check(spec),
            preview_runtime: None,
        }
    }
}

pub(crate) fn preflight(spec: &SandboxSpec, preview_runtime: &Path) -> Result<(), SandboxError> {
    let mut spec = BoxSpec::from(spec);
    spec.preview_runtime = Some(preview_runtime);
    let checked = resolve(&spec, |error| error)?;
    check_state_mounts(&spec, &checked)?;
    checked_login(&spec, &checked.grants).map(drop)
}

impl BoxSpec<'_> {
    /// Attach a public description of the stage, keeping the cause for the daemon's log.
    fn check_diagnostic<T>(
        &self,
        result: Result<T, SandboxError>,
        reason: impl FnOnce(&SandboxError) -> &'static str,
    ) -> Result<T, SandboxError> {
        if matches!(self.run, Run::Check(_)) {
            result.map_err(|err| SandboxError::CheckSetup {
                reason: reason(&err),
                cause: Box::new(err),
            })
        } else {
            result
        }
    }
}

struct CheckMounts {
    state: PathBuf,
    notes: PathBuf,
    skills: PathBuf,
}

/// What [`resolve`] checked, before anything was written on the host.
pub(crate) struct Checked {
    identity: Option<(String, String)>,
    dir: PathBuf,
    ro: Vec<PathBuf>,
    rw: Vec<PathBuf>,
    git_rw: Vec<PathBuf>,
    /// Links first, then the files and package folders they lead to (see [`FileMounts`]).
    bin_mounts: Vec<Mount>,
    wrapper_program: Option<PathBuf>,
    /// The seat's files and folders, canonical (see [`check_seat_path`]); no grants.
    seat_ro: Vec<PathBuf>,
    seat_rw: Vec<PathBuf>,
    /// `(canonical source, destination)` (see [`check_overlay`]).
    seat_overlays: Vec<(PathBuf, PathBuf)>,
    agent_state: Option<PathBuf>,
    check: Option<CheckMounts>,
    pub(crate) grants: EffectiveGrants,
}

/// Validates and canonicalizes everything the box is given, and works out its grants, writing nothing: a start that
/// [`crate::check_subgrant`] refuses leaves no placeholder in any host folder.
pub(crate) fn resolve(
    spec: &BoxSpec<'_>,
    login_error: impl Fn(SandboxError) -> SandboxError,
) -> Result<Checked, SandboxError> {
    let home = spec.host_home;
    // Both boxes get the validated seat configuration and daemon-set ATM_CORE_HOME.
    // Harness-generated variables are added separately to agent boxes below.
    validate_env(&spec.config.env)?;
    let identity = spec
        .config
        .git
        .as_deref()
        .map(validate_git_identity)
        .transpose()?;
    let agent_state = match spec.run {
        Run::Agent(agent) => Some(agent_state(spec, agent)?),
        Run::Check(_) => None,
    };
    let dir = spec.check_diagnostic(check_grant_dir(spec.dir, home, spec.paths), |err| {
        if matches!(err, SandboxError::MissingDir { .. }) {
            "the seat's working folder is missing or inaccessible"
        } else {
            "the seat's working folder cannot be mounted"
        }
    })?;
    let grant_dirs = |raw: &[PathBuf]| -> Result<Vec<PathBuf>, SandboxError> {
        let mut out = Vec::new();
        for path in raw {
            let dir = spec.check_diagnostic(check_grant_dir(path, home, spec.paths), |err| {
                if matches!(err, SandboxError::MissingDir { .. }) {
                    "a configured folder grant is missing or inaccessible"
                } else {
                    "a configured folder grant cannot be mounted"
                }
            })?;
            push_unique(&mut out, dir);
        }
        Ok(out)
    };
    let mut ro = grant_dirs(&spec.config.ro)?;
    let mut rw = grant_dirs(&spec.config.rw)?;
    let seat_paths = |raw: &[PathBuf], writable| -> Result<Vec<PathBuf>, SandboxError> {
        let mut out = Vec::new();
        for path in raw {
            push_unique(&mut out, check_seat_path(spec, path, writable)?);
        }
        Ok(out)
    };
    let (agent, check) = match spec.run {
        Run::Agent(agent) => (Some(agent), None),
        Run::Check(check) => (None, Some(check_mounts(spec, check)?)),
    };
    let seat = agent.and_then(|spec| spec.seat.as_ref());
    let (seat_ro, seat_rw) = match seat {
        Some(seat) => (
            seat_paths(&seat.ro_paths, false)?,
            seat_paths(&seat.rw_paths, true)?,
        ),
        None => (Vec::new(), Vec::new()),
    };
    let mut seat_overlays = Vec::new();
    for (src, dst) in seat.into_iter().flat_map(|seat| &seat.overlays) {
        push_unique(&mut seat_overlays, check_overlay(spec, src, dst)?);
    }
    if !fs::metadata(spec.bwrap_program).is_ok_and(|meta| meta.is_file()) {
        return Err(SandboxError::MissingBinary {
            path: spec.bwrap_program.to_path_buf(),
            why: "not an existing file".into(),
        });
    }
    let logins = crate::login_list(spec.config, home, spec.paths).map_err(&login_error)?;
    let auth_override = spec
        .config
        .auth_dir
        .as_deref()
        .map(|raw| check_login_dir(raw, home, spec.paths))
        .transpose()
        .map_err(login_error)?;
    let mut hidden_logins = logins.clone().unwrap_or_default();
    let custom_auth_dir = match spec.run {
        Run::Agent(agent) => {
            for path in &agent.login_masks {
                push_unique(&mut hidden_logins, path.clone());
            }
            auth_override.or_else(|| logins.as_ref()?.first().cloned())
        }
        Run::Check(check) => {
            if let Some(path) = auth_override {
                push_unique(&mut hidden_logins, path);
            }
            for path in default_login_roots(home)
                // agy's login is below ~/.gemini. Its siblings can also contain credentials if
                // that entire top-level folder resolves outside the home mask.
                .chain([home.join(".gemini")])
                .chain(
                    check
                        .known_logins
                        .iter()
                        .map(|path| atm_core::paths::expand_tilde(path, home)),
                )
            {
                if let Some(root) = login_mask_root(path, home)? {
                    push_unique(&mut hidden_logins, root);
                }
            }
            None
        }
    };
    if let Some(check) = &check {
        hidden_logins.sort_by_key(|path| path.components().count());
        let roots = std::mem::take(&mut hidden_logins);
        for path in roots {
            if !hidden_logins.iter().any(|root| path.starts_with(root)) {
                hidden_logins.push(path);
            }
        }
        if hidden_logins
            .iter()
            .any(|login| login.starts_with(&check.state) || check.state.starts_with(login))
        {
            return Err(SandboxError::BadLogins(
                "a login overlaps the atm state folder",
            ));
        }
        let inside_login = |path: &Path| hidden_logins.iter().any(|login| path.starts_with(login));
        if inside_login(&dir) {
            return Err(SandboxError::BadLogins(
                "the seat's working folder is inside a login",
            ));
        }
        // A check cannot use these grants, even when the same seat can access them in an agent box.
        // An ancestor grant still applies, with a separate mask over every login inside it.
        ro.retain(|path| !inside_login(path));
        rw.retain(|path| !inside_login(path));
    }
    // Backing worktree git dirs are writable grants too.
    let check_logins = if check.is_some() {
        &hidden_logins[..]
    } else {
        &[]
    };
    let mut git_rw = Vec::new();
    for writable in std::iter::once(&dir).chain(&rw) {
        let backing = spec.check_diagnostic(
            backing_git_dirs(writable, home, spec.paths, check_logins),
            |_| "a writable folder has Git metadata that cannot be used in a check",
        )?;
        for extra in backing {
            push_unique(&mut git_rw, check_grant_dir(&extra, home, spec.paths)?);
        }
    }

    let mut writable = vec![dir.clone()];
    for path in rw.iter().chain(&git_rw) {
        push_unique(&mut writable, path.clone());
    }
    let state = check
        .as_ref()
        .map(|check| check.state.as_path())
        .or(agent_state.as_deref())
        .unwrap_or(&spec.paths.root);
    let mut files = FileMounts::new(home, state, spec.paths);
    // A grant preview may not have a default login on disk yet. Preparing a real box must find the same login.
    let active_login = agent.and_then(|agent| {
        custom_auth_dir
            .clone()
            .or_else(|| default_auth_dir(agent.harness, home).ok())
    });
    // Exempt the checked login only when the box sees it where it is on the host: mounted elsewhere, what is locked
    // and hidden there would be open at the package folder's own path.
    files.own_login = agent.and_then(|agent| {
        let dir = active_login.as_ref()?;
        (boxed_login(agent.harness, dir, home) == *dir).then(|| dir.clone())
    });
    if let Some(agent) = agent {
        files.writable.extend(
            writable
                .iter()
                .chain(&seat_rw)
                .chain(&files.own_login)
                .cloned(),
        );
        // A relocated login is a mutable source but not a grant at its host path.
        files.mutable_logins.extend(active_login.iter().cloned());
        if agent.harness == HarnessKind::Pi {
            // Treat the shared source as mutable even if the auth.json link that made it writable is now gone.
            files
                .mutable_logins
                .extend(fs::canonicalize(home.join(SHARED_PI_LOGIN)).ok());
        }
        // Check the individual defaults too: one may be redirected inside a different, selected login.
        files.known_logins.extend(
            default_login_roots(home).chain(
                agent
                    .known_logins
                    .iter()
                    .chain(&hidden_logins)
                    .chain(&active_login)
                    .cloned(),
            ),
        );
    }
    if check.is_some() {
        files.writable.clone_from(&writable);
        files.mutable_logins.clone_from(&hidden_logins);
    }
    spec.check_diagnostic(atm_file(spec.atm_bin, &mut files), |_| {
        "the daemon's atm executable is not usable"
    })?;
    if check.is_some() {
        // Do not change the check's existing host config mounts.
        files.writable.clear();
        files.mutable_logins.clear();
    }
    let wrapper_program = agent
        .map(|agent| agent_files(agent, &mut files))
        .transpose()?
        .flatten();
    add_host_configs(&mut files)?;
    let bin_mounts = files.into_mounts();
    let grants = EffectiveGrants {
        env: spec.config.env.clone(),
        readable: ro.clone(),
        writable,
        harness: agent.map(|spec| spec.harness),
        custom_auth_dir,
        hidden_logins,
        active_login,
        logins: agent.and(logins),
        offline: spec.config.offline,
        manage: agent.is_some_and(|spec| spec.manage),
        has_wrapper: agent.is_some_and(|spec| !spec.wrapper.is_empty()),
        personal: agent.is_some() && spec.config.personal,
    };
    Ok(Checked {
        identity,
        dir,
        ro,
        rw,
        git_rw,
        bin_mounts,
        wrapper_program,
        seat_ro,
        seat_rw,
        seat_overlays,
        agent_state,
        check,
        grants,
    })
}

fn default_login_roots(home: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    [
        HarnessKind::Claude,
        HarnessKind::Pi,
        HarnessKind::Codex,
        HarnessKind::Agy,
        HarnessKind::Freehand,
    ]
    .into_iter()
    .map(move |kind| default_auth_path(kind, home))
    // Pi's shared login is protected as well as the normal harness defaults.
    .chain([home.join(SHARED_PI_LOGIN)])
}

fn login_mask_root(path: PathBuf, home: &Path) -> Result<Option<PathBuf>, SandboxError> {
    let malformed = || SandboxError::BadLogins("invalid root for a check's login mask");
    if !path.is_absolute() {
        return Err(malformed());
    }
    // A login named in another seat or a previous run may no longer exist. A login under home
    // may resolve outside the home mask. Use the real path of any remaining login folder.
    match fs::canonicalize(&path) {
        Ok(root) if home.starts_with(&root) => Err(malformed()),
        Ok(root) => Ok(root.is_dir().then_some(root)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(SandboxError::io(&path, err)),
    }
}

fn add_host_configs(files: &mut FileMounts<'_>) -> Result<(), SandboxError> {
    // Single files only: `~/.config/git` also holds git-credential-store's `credentials`. rustup's proxies, never the
    // rest of `~/.cargo/bin`, which holds whatever else the owner installed.
    let configs = [
        ".gitconfig",
        ".gitconfig-public",
        ".config/git/config",
        ".config/git/ignore",
        ".config/git/attributes",
    ];
    let proxies = ["cargo", "rustc", "rustfmt", "cargo-clippy"].map(|t| format!(".cargo/bin/{t}"));
    for name in configs
        .iter()
        .copied()
        .chain(proxies.iter().map(String::as_str))
    {
        let path = files.home.join(name);
        if fs::symlink_metadata(&path).is_ok() {
            files.add(&path, false)?;
        }
    }
    Ok(())
}

fn atm_file(path: &Path, files: &mut FileMounts<'_>) -> Result<(), SandboxError> {
    // `atm` is mounted alone, never as a package. It must be a regular file outside `<state>`.
    let chain = link_chain(path)?;
    if !fs::symlink_metadata(&chain.target).is_ok_and(|meta| meta.is_file())
        || files
            .launch_paths(path, &chain)
            .any(|hop| hop.starts_with(files.state))
    {
        return Err(SandboxError::ForbiddenPath {
            path: path.to_path_buf(),
            why: "atm must be a regular file outside the state folder".into(),
        });
    }
    files.add_chain(path, chain, false)
}

fn agent_files(
    spec: &SandboxSpec,
    files: &mut FileMounts<'_>,
) -> Result<Option<PathBuf>, SandboxError> {
    let state = files.state;
    if spec.harness_bin != spec.atm_bin {
        files.add(&spec.harness_bin, true)?;
    }
    let wrapper = spec
        .wrapper
        .first()
        .map(|word| atm_core::paths::expand_tilde(Path::new(word), &spec.host_home));
    if let Some(path) = &wrapper {
        if path.starts_with(&spec.host_home) || path.starts_with("/tmp") {
            files.add(path, true)?;
        } else if path.is_absolute()
            && (path.starts_with(state)
                || fs::canonicalize(path).is_ok_and(|target| target.starts_with(state)))
        {
            return Err(SandboxError::AgentState("contains a launch executable"));
        }
    }
    Ok(wrapper)
}

fn agent_state(spec: &BoxSpec<'_>, agent: &SandboxSpec) -> Result<PathBuf, SandboxError> {
    let state = canonical_state(spec)?;
    if spec.host_home.starts_with(&state) {
        return Err(SandboxError::AgentState("covers the home folder"));
    }
    // The scratch bind would cover (or land on the wrong side of) a mask at an overlapping path.
    // Keep the box's kernel filesystems and the roots needed for system executables and libraries.
    if ["/dev", "/proc", "/sys", BOX_SCRATCH]
        .iter()
        .any(|root| overlaps(&state, Path::new(root)))
        || ["/etc", "/usr/bin", "/usr/lib", "/bin", "/lib", "/lib64"]
            .iter()
            .any(|root| Path::new(root).starts_with(&state))
    {
        return Err(SandboxError::AgentState(
            "overlaps the box's required filesystem",
        ));
    }
    validate_state_run(&state, &agent.state_run)?;
    // Agents need the CLI. The listener can have a shorter configured alias unavailable in the box.
    if SocketAddr::from_pathname(Paths::at(&state).socket()).is_err() {
        return Err(SandboxError::AgentState(
            "socket path is too long inside the box",
        ));
    }
    Ok(state)
}

fn validate_state_run(state: &Path, run: &Path) -> Result<(), SandboxError> {
    if !fs::canonicalize(run).is_ok_and(|run| run == Paths::at(state).run() && run.is_dir()) {
        return Err(SandboxError::AgentState(
            "run folder must be a real directory inside state",
        ));
    }
    Ok(())
}

fn check_mounts(spec: &BoxSpec<'_>, check: &CheckSpec) -> Result<CheckMounts, SandboxError> {
    let paths = spec.paths;
    let state = spec.check_diagnostic(canonical_state(spec), |_| {
        "the daemon's state folder is inaccessible"
    })?;
    // A check can run without calling atm, even when a short state alias was needed to listen.
    spec.check_diagnostic(validate_state_run(&state, &paths.run()), |_| {
        "the daemon's socket folder is not usable"
    })?;
    let notes = spec.check_diagnostic(
        check_seat_path(spec, &paths.seat_notes(&check.seat), true),
        |_| "the seat's notes folder is not usable",
    )?;
    let skills = spec.check_diagnostic(
        check_seat_path(spec, &paths.seat_skills(&check.seat), true),
        |_| "the seat's skills folder is not usable",
    )?;
    Ok(CheckMounts {
        state,
        notes,
        skills,
    })
}

fn canonical_state(spec: &BoxSpec<'_>) -> Result<PathBuf, SandboxError> {
    fs::canonicalize(&spec.paths.root).map_err(|err| SandboxError::MissingDir {
        path: spec.paths.root.clone(),
        why: err.to_string(),
    })
}

/// Checks one seat overlay: its source as a read-only seat path (see [`check_seat_path`]), and its destination as an
/// absolute place under home with no `..`, where every harness keeps the files a seat replaces.
fn check_overlay(
    spec: &BoxSpec<'_>,
    src: &Path,
    dst: &Path,
) -> Result<(PathBuf, PathBuf), SandboxError> {
    let src = check_seat_path(spec, src, false)?;
    let below_home = dst.strip_prefix(spec.host_home).is_ok_and(|rel| {
        rel.components().next().is_some()
            && rel
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    });
    if !below_home {
        return Err(SandboxError::ForbiddenPath {
            path: dst.to_path_buf(),
            why: "seat overlay must land below home, with no `..`".into(),
        });
    }
    Ok((src, dst.to_path_buf()))
}

/// Checks one path `atmd` named for a seat's box and returns it canonical. It must exist and sit, through no link and no
/// `..` below `<state>`, in a seat's folder (`seats/<name>/...`), or, read-only, in the shared `skills/` or `mcps/`
/// library or this agent's own `agents/<id>/seat-runtime`. A seat writes its `notes/` and `skills/`, so a link there
/// could otherwise mount `~/.ssh`, another seat's notes or the message log into its next box.
fn check_seat_path(
    spec: &BoxSpec<'_>,
    path: &Path,
    writable: bool,
) -> Result<PathBuf, SandboxError> {
    let refuse = |why: String| SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: format!("seat mount {why}"),
    };
    if !writable
        && spec
            .preview_runtime
            .is_some_and(|root| path.starts_with(root))
    {
        // This source was generated by the daemon for this check, not supplied by a seat.
        // Validate it without projecting a mount from scratch into any real launch.
        return match fs::canonicalize(path) {
            Ok(real) if real == path => Ok(real),
            _ => Err(refuse("is not a real path in preflight scratch".into())),
        };
    }
    let state = canonical_state(spec)?;
    let in_state = |p: &'_ Path| -> Option<PathBuf> {
        let rel = p
            .strip_prefix(&spec.paths.root)
            .or_else(|_| p.strip_prefix(&state))
            .ok()?;
        rel.components()
            .all(|part| matches!(part, Component::Normal(_)))
            .then(|| rel.to_path_buf())
    };
    let Some(rel) = in_state(path) else {
        return Err(refuse(
            "must lie inside the atm state folder, with no `..`".into(),
        ));
    };
    let runtime = match spec.run {
        Run::Agent(agent) => in_state(&agent.scratch_dir.with_file_name("seat-runtime")),
        Run::Check(_) => None,
    };
    let place = rel.components().count() >= 2 && rel.starts_with("seats")
        || !writable
            && (rel.starts_with("skills")
                || rel.starts_with("mcps")
                || runtime.is_some_and(|own| rel.starts_with(own)));
    if !place {
        let what = if writable { "writable" } else { "read-only" };
        return Err(refuse(format!("may not be {what} here")));
    }
    let canonical = fs::canonicalize(path).map_err(|err| SandboxError::MissingDir {
        path: path.to_path_buf(),
        why: err.to_string(),
    })?;
    if canonical != state.join(&rel) {
        let why = format!("is or passes through a link (to {})", canonical.display());
        return Err(refuse(why));
    }
    Ok(canonical)
}

/// Shared by real setup and the preflight that does not create any mounts.
fn check_state_mounts(spec: &BoxSpec<'_>, checked: &Checked) -> Result<(), SandboxError> {
    let Some(state) = &checked.agent_state else {
        return Ok(());
    };
    if canonical_state(spec)? != *state {
        return Err(SandboxError::AgentState("changed during setup"));
    }
    if checked
        .grants
        .hidden_logins
        .iter()
        .any(|login| overlaps(state, login))
    {
        return Err(SandboxError::AgentState("overlaps a hidden login"));
    }
    if checked
        .seat_overlays
        .iter()
        .any(|(_, dst)| overlaps(state, dst))
    {
        return Err(SandboxError::AgentState(
            "overlaps a seat overlay destination",
        ));
    }
    Ok(())
}

fn checked_login(
    spec: &BoxSpec<'_>,
    grants: &EffectiveGrants,
) -> Result<Option<PathBuf>, SandboxError> {
    let Run::Agent(agent) = spec.run else {
        return Ok(None);
    };
    let login = mount_login(
        agent.harness,
        spec.host_home,
        spec.config
            .auth_dir
            .as_deref()
            .or_else(|| spec.config.logins.as_ref()?.first().map(PathBuf::as_path)),
        spec.paths,
    )?;
    if Some(login.as_path()) != grants.active_login.as_deref() {
        return Err(SandboxError::ForbiddenPath {
            path: login,
            why: "auth_dir changed while the start was being checked".into(),
        });
    }
    Ok(Some(login))
}

/// Makes the placeholders and the scratch folder for what [`resolve`] checked, opens a descriptor on every grant, lock
/// and pin, and builds the `bwrap` command line. Refuses a start whose folders changed since they were checked.
pub(crate) fn prepare(
    spec: &BoxSpec<'_>,
    checked: Checked,
) -> Result<PreparedSandbox, SandboxError> {
    let home = spec.host_home;
    let state = &spec.paths.root;
    check_state_mounts(spec, &checked)?;
    let agent = match spec.run {
        Run::Agent(agent) => Some(agent),
        Run::Check(_) => None,
    };
    let Checked {
        identity,
        dir,
        ro,
        rw,
        git_rw,
        bin_mounts,
        wrapper_program,
        seat_ro,
        seat_rw,
        seat_overlays,
        agent_state,
        check,
        mut grants,
    } = checked;
    let changed = |path: &Path, what: &str| SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: format!("{what} changed while the start was being checked"),
    };

    // 2. Git: lock hooks and config of every writable repo; mount backing worktree git dirs writable.
    let mut git_locks = Vec::new();
    let mut git_worktree_dirs = Vec::new();
    let mut git_worktrees_rw = Vec::new();
    let mut main_worktrees = None;
    let check_logins = if check.is_some() {
        &grants.hidden_logins[..]
    } else {
        &[]
    };
    for writable in std::iter::once(&dir).chain(&rw) {
        let git = spec.check_diagnostic(
            protect_git(writable, home, spec.paths, check_logins),
            |_| "a writable folder's Git metadata could not be protected",
        )?;
        if let Some(extra) = git.extra_rw.iter().find(|extra| !git_rw.contains(extra)) {
            return Err(changed(extra, "a backing git dir"));
        }
        for lock in git.ro_locks {
            push_unique(&mut git_locks, (lock.clone(), lock));
        }
        if writable == &dir && git.worktree_rw.is_none() {
            // A main checkout has to create and remove worktrees from inside its box.
            main_worktrees = git.worktree_dirs.first().cloned();
        }
        for worktrees in git.worktree_dirs {
            push_unique(&mut git_worktree_dirs, worktrees);
        }
        if let Some(worktree) = git.worktree_rw {
            push_unique(&mut git_worktrees_rw, worktree);
        }
    }
    let mut git_worktrees_ro = Vec::new();
    let mut git_sibling_binds = Vec::new();
    for root in git_worktree_dirs {
        // Seal only containers we need for a linked checkout. A standalone Git dir (including
        // submodules) may have no container at all; if it does, Git can remove it when empty.
        if Some(&root) != main_worktrees.as_ref()
            && git_worktrees_rw
                .iter()
                .any(|entry| entry.parent() == Some(root.as_path()))
        {
            git_worktrees_ro.push(root);
        } else {
            git_sibling_binds.extend(
                spec.check_diagnostic(worktree_siblings(&root, &git_worktrees_rw), |_| {
                    "a writable folder's Git metadata could not be protected"
                })?,
            );
        }
    }

    // 3. Harness login mount.
    let harness = agent
        .zip(checked_login(spec, &grants)?)
        .map(|(agent, login)| {
            prepare_harness(
                agent.harness,
                home,
                &login,
                &dir,
                agent
                    .seat
                    .as_ref()
                    .is_some_and(|seat| seat.mask_harness_personal),
            )
        })
        .transpose()?;
    if let Some((state, h)) = agent_state.as_ref().zip(harness.as_ref()) {
        if h.rw_binds
            .iter()
            .chain(&h.ro_binds)
            .chain(&h.rw_after_ro)
            .chain(&h.ro_last)
            .any(|(src, dst)| overlaps(src, state) || overlaps(dst, state))
            || h.tmpfs_dirs
                .iter()
                .chain(&h.masks)
                .chain(h.ro_data.iter().map(|(dst, _)| dst))
                .any(|dst| overlaps(dst, state))
        {
            return Err(SandboxError::AgentState("overlaps a harness mount"));
        }
    }
    // 4. Agents have a clean host scratch folder. A check's scratch exists only inside the box.
    if let Some(agent) = agent {
        prepare_scratch(&agent.scratch_dir)?;
    }

    // 5. The mounts, in order: later mounts cover earlier ones.
    let mut mounts = vec![
        Mount::same(Kind::RoBind, "/"),
        Mount::same(Kind::Dev, "/dev"),
        Mount::same(Kind::Proc, "/proc"),
        Mount::same(Kind::Tmpfs, "/tmp"),
        Mount::same(Kind::Tmpfs, SYSTEM_RUN),
        Mount::same(Kind::Tmpfs, home),
    ];
    let hidden_roots = agent_state
        .iter()
        .chain(check.iter().map(|check| &check.state))
        .chain(grants.hidden_logins.iter().filter(|_| check.is_some()));
    let tool_mount = |src: &Path, dst: &Path| -> Result<Option<Mount>, SandboxError> {
        let target = fs::canonicalize(src).map_err(|err| SandboxError::io(src, err))?;
        // A redirected tool tree/cache may otherwise re-export a protected tree under a different
        // name, where the mask on the canonical path does not hide it.
        if target != dst && hidden_roots.clone().any(|p| overlaps(p, &target)) {
            return Ok(None);
        }
        Ok(Some(Mount::new(Kind::RoBindFd, target, dst)))
    };
    for tree in tool_trees(home) {
        mounts.extend(tool_mount(&tree, &tree)?);
    }
    for mount in bin_mounts {
        if !mounts.contains(&mount) {
            mounts.push(mount);
        }
    }
    if let Some(state) = &agent_state {
        // The root bind (and a tool tree at its original path) can expose state. Mask it before
        // restoring only the run folder and the approved seat mounts below.
        mounts.push(Mount::same(Kind::Tmpfs, state));
        mounts.push(Mount::same(Kind::RoBindFd, state.join("run")));
    }

    if let Some(agent) = agent {
        mounts.push(Mount::new(Kind::Bind, &agent.scratch_dir, BOX_SCRATCH));
    } else {
        // A private tmpfs, not a host directory that another agent could read through its
        // root bind (even if the other agent started before the check).
        mounts.push(Mount::same(
            Kind::SizedTmpfs(CHECK_SCRATCH_BYTES),
            BOX_SCRATCH,
        ));
        mounts.extend(
            SCRATCH_DIRS.map(|dir| Mount::same(Kind::Dir, Path::new(BOX_SCRATCH).join(dir))),
        );
    }
    for cache in ["registry", "git"] {
        let host_cache = home.join(".cargo").join(cache);
        if host_cache.is_dir() {
            let boxed = Path::new(BOX_SCRATCH).join("cargo-home").join(cache);
            mounts.extend(tool_mount(&host_cache, &boxed)?);
        }
    }
    // From here on every source is a grant, lock or pin, any of which another box may be able to swap: by descriptor.
    // A seat's own folders go with the grants: read-only ones first, so a writable seat folder inside one stays writable.
    mounts.extend(
        ro.iter()
            .chain(&seat_ro)
            .map(|path| Mount::same(Kind::RoBindFd, path)),
    );

    // Every writable mount (including reopens inside read-only Git worktrees/), then the harness's private folders,
    // then every file lock and a seat's masks; finally the harness's own reopens and the last locks inside those.
    let mut writable: Vec<(PathBuf, PathBuf)> = harness
        .as_ref()
        .map_or_else(Vec::new, |h| h.rw_binds.clone());
    for path in std::iter::once(&dir)
        .chain(&rw)
        .chain(&git_rw)
        .chain(&seat_rw)
        .chain(&git_worktrees_rw)
    {
        push_unique(&mut writable, (path.clone(), path.clone()));
    }
    let locks: Vec<(PathBuf, PathBuf)> = harness
        .iter()
        .flat_map(|h| h.ro_binds.iter().cloned())
        .chain(git_locks)
        .collect();
    if let Some(h) = &harness {
        grants.hidden_logins.retain(|p| p != &h.active_login);
        if grants
            .hidden_logins
            .iter()
            .any(|p| h.active_login.starts_with(p) || p.starts_with(&h.active_login))
        {
            return Err(SandboxError::BadLogins("active and hidden logins overlap"));
        }
    }
    let mut all_masks = harness.as_ref().map_or_else(Vec::new, |h| h.masks.clone());
    for p in &grants.hidden_logins {
        if grants
            .writable
            .iter()
            .chain(&grants.readable)
            .any(|root| root.starts_with(p))
        {
            return Err(SandboxError::BadLogins(
                "a sandbox mount is inside an unselected login",
            ));
        }
        // Pi always binds its chosen source onto ~/.pi. That bind already hides the
        // host's default login; masking its destination would hide the chosen one too.
        if harness.as_ref().is_some_and(|h| {
            h.rw_binds
                .iter()
                .any(|(src, dst)| src == &h.active_login && dst == p)
        }) {
            continue;
        }
        if p.try_exists().map_err(|err| SandboxError::io(p, err))? {
            push_unique(&mut all_masks, p.clone());
        }
    }
    let masks = &all_masks;
    let hidden: Vec<(PathBuf, PathBuf)> = masks.iter().map(|p| (p.clone(), p.clone())).collect();
    let binds = |list: Vec<(PathBuf, PathBuf)>, kind| {
        list.into_iter().map(move |(s, d)| Mount::new(kind, s, d))
    };
    let worktree_locks: Vec<_> = git_worktrees_ro
        .iter()
        .chain(&git_sibling_binds)
        .map(|path| (path.clone(), path.clone()))
        .collect();
    let writable =
        pinned_shallowest_first(writable, &[&locks[..], &hidden, &worktree_locks].concat());
    // A broad writable grant (or its intermediate pins) must not restore sibling metadata.
    // Only a validated linked checkout can reopen its entry beneath a read-only worktrees/.
    let outside_siblings = |path: &Path| {
        !git_sibling_binds
            .iter()
            .any(|entry| path.starts_with(entry))
            && git_worktrees_ro.iter().all(|root| {
                !path.starts_with(root)
                    || git_worktrees_rw.iter().any(|entry| {
                        entry.parent() == Some(root.as_path()) && path.starts_with(entry)
                    })
            })
    };
    let mut layers: Vec<_> = writable
        .into_iter()
        .filter(|(src, dst)| outside_siblings(src) && outside_siblings(dst))
        .map(|(src, dst)| Mount::new(Kind::BindFd, src, dst))
        .chain(binds(worktree_locks, Kind::RoBindFd))
        .collect();
    layers.sort_by_key(|mount| mount.dst.components().count());
    mounts.extend(layers);
    mounts.extend(
        harness
            .iter()
            .flat_map(|h| &h.tmpfs_dirs)
            .map(|path| Mount::same(Kind::Tmpfs, path)),
    );
    let mut read_only: Vec<Mount> = binds(locks, Kind::RoBindFd).collect();
    if !masks.is_empty() {
        // A seat's masks join the locks shallowest first (plain boxes keep their order), so each lands on top of a
        // lock above it (agy's `config/`) and a lock inside it (a hook script in `skills/`) still gets its mount point
        // while the tmpfs is writable; then each is made read-only, so the harness cannot refill it.
        read_only.extend(masks.iter().map(|path| Mount::same(Kind::Tmpfs, path)));
        read_only.sort_by_key(|mount| mount.dst.components().count());
    }
    mounts.extend(read_only);
    // A seat's overlays win over its masks and empty-form files. One inside a mask gets its mount point while that
    // tmpfs is still writable; the others come last, each in place of the empty-form file at its destination.
    // Captured: bubblewrap 0.13.1, 2026-12-03 — a bind onto a `--ro-bind-data` file fails (`Unable to mount source on
    // destination: No such file or directory`).
    let overlaid: Vec<PathBuf> = seat_overlays.iter().map(|(_, dst)| dst.clone()).collect();
    let (in_masks, last): (Vec<_>, Vec<_>) = seat_overlays
        .into_iter()
        .partition(|(_, dst)| masks.iter().any(|mask| dst.starts_with(mask)));
    mounts.extend(binds(in_masks, Kind::RoBindFd));
    mounts.extend(masks.iter().map(|path| Mount::same(Kind::RemountRo, path)));
    if let Some(h) = &harness {
        let reopened = pinned_shallowest_first(h.rw_after_ro.clone(), &h.ro_last);
        mounts.extend(binds(reopened, Kind::BindFd));
        mounts.extend(binds(h.ro_last.clone(), Kind::RoBindFd));
    }
    if let Some(check) = &check {
        // The read-only root bind exposes external state. Cover the canonical tree even if the
        // configured path is an alias, then restore the run folder and the seat's two mounts.
        mounts.push(Mount::same(Kind::Tmpfs, &check.state));
        mounts.push(Mount::same(Kind::RoBindFd, check.state.join("run")));
        mounts.push(Mount::same(Kind::BindFd, &check.notes));
        mounts.push(Mount::same(Kind::BindFd, &check.skills));
        mounts.push(Mount::same(Kind::RemountRo, &check.state));
    }

    // 6. The command line.
    let mut a = Args(vec![arg(spec.bwrap_program)?]);
    a.flags(&[
        "--die-with-parent",
        "--new-session",
        "--unshare-pid",
        "--unshare-ipc",
    ]);
    if grants.offline {
        a.flags(&["--unshare-net"]);
    }
    let tail_mounts: Vec<Mount> = binds(last, Kind::RoBindFd)
        .chain(
            harness
                .iter()
                .flat_map(|h| h.ro_data.iter())
                .filter(|(dst, _)| !overlaid.contains(dst))
                .map(|(dst, text)| Mount::same(Kind::RoBindData(text), dst)),
        )
        .collect();
    let mut fds = Vec::new();
    let mut pinned = HashMap::new();
    let resolver_masks = std::iter::once(home)
        .chain(agent_state.as_deref())
        .chain(check.iter().map(|check| check.state.as_path()))
        .chain(masks.iter().map(PathBuf::as_path))
        .chain(["/tmp", BOX_SCRATCH, "/dev", "/proc", "/sys"].map(Path::new));
    for mount in &mounts {
        spec.check_diagnostic(a.mount(mount, &mut fds, &mut pinned), |_| {
            if mount.dst == Path::new(BOX_SCRATCH) {
                "the check's scratch folder could not be mounted"
            } else {
                "a required mount could not be prepared for the check"
            }
        })?;
        if mount.kind == Kind::Tmpfs && mount.dst == Path::new(SYSTEM_RUN) {
            let _ = a.restore_resolver(
                resolver_masks.clone(),
                mounts.iter().chain(&tail_mounts),
                &mut fds,
            );
        }
    }
    for mount in &tail_mounts {
        spec.check_diagnostic(a.mount(mount, &mut fds, &mut pinned), |_| {
            "a required mount could not be prepared for the check"
        })?;
    }
    let watch_paths = collect_watch_paths(
        mounts.iter().chain(&tail_mounts),
        &git_sibling_binds,
        &git_worktrees_rw,
    );
    let mut watch_locks = Vec::with_capacity(watch_paths.len());
    for (path, box_path) in watch_paths {
        let (dev, ino) = match pinned.get(&path) {
            Some(&id) => id,
            None => {
                let (_fd, id) = spec.check_diagnostic(pin_with_id(&path), |_| {
                    "a required mount could not be prepared for the check"
                })?;
                id
            }
        };
        watch_locks.push(WatchLock {
            path,
            box_path,
            dev,
            ino,
        });
    }
    if let Some(inbox) = agent.and_then(|agent| agent.image_inbox.as_deref()) {
        let inbox = prepare_image_inbox(state, inbox)?;
        a.mount(
            &Mount::new(Kind::RoBindFd, inbox, BOX_IMAGES),
            &mut fds,
            &mut pinned,
        )?;
    }
    if let Some(state) = &agent_state {
        a.mount(&Mount::same(Kind::RemountRo, state), &mut fds, &mut pinned)?;
    }
    a.path("--chdir", &dir)?;
    a.flags(&["--clearenv"]);
    a.env("HOME", arg(home)?);
    a.env(
        "PATH",
        search_path(
            home,
            spec.atm_bin,
            agent.map(|agent| agent.harness_bin.as_path()),
        )?,
    );
    a.env("TMPDIR", format!("{BOX_SCRATCH}/tmp"));
    a.env("CARGO_HOME", format!("{BOX_SCRATCH}/cargo-home"));
    a.env("RUSTUP_HOME", arg(&home.join(".rustup"))?);
    if let Some(state) = agent_state
        .as_ref()
        .or_else(|| check.as_ref().map(|check| &check.state))
    {
        a.env("ATM_CORE_HOME", arg(state)?);
    }
    a.env("LANG", host_var("LANG").unwrap_or_else(|| "C.UTF-8".into()));
    a.env(
        "TERM",
        host_var("TERM").unwrap_or_else(|| "xterm-256color".into()),
    );
    for key in ["USER", "SHELL"] {
        if let Some(value) = host_var(key) {
            a.env(key, value);
        }
    }
    for (key, value) in harness.iter().flat_map(|h| &h.envs) {
        a.env(key, value.clone());
    }
    if let Some(root) = agent
        .and_then(|agent| agent.seat.as_ref())
        .and_then(|s| s.pi_memory_home.as_deref())
    {
        a.env("CLAUDE_CONFIG_DIR", arg(root)?);
    }
    if let Some((name, email)) = identity {
        for role in ["AUTHOR", "COMMITTER"] {
            a.env(&format!("GIT_{role}_NAME"), name.clone());
            a.env(&format!("GIT_{role}_EMAIL"), email.clone());
        }
    }
    for (key, value) in &grants.env {
        a.env(key, value.clone());
    }
    if let (Some(agent), Some(harness)) = (agent, &harness) {
        add_trace_env(&mut a, agent, &harness.envs);
    }

    a.flags(&["--"]);
    match spec.run {
        Run::Agent(agent) => {
            if let Some(program) = wrapper_program {
                a.0.push(arg(&program)?);
                a.0.extend(agent.wrapper.iter().skip(1).cloned());
            }
            a.0.extend(agent.harness_argv.iter().cloned());
        }
        Run::Check(check) => {
            a.flags(&["/bin/sh", "-c", &check.command]);
        }
    }

    Ok(PreparedSandbox {
        argv: a.0,
        dir,
        grants,
        fds,
        watch_locks,
    })
}

fn add_trace_env(a: &mut Args, spec: &SandboxSpec, harness_env: &[(String, String)]) {
    if let (HarnessKind::Claude, Some((id, seat))) = (spec.harness, &spec.agent) {
        const KEY: &str = "OTEL_RESOURCE_ATTRIBUTES";
        let existing = spec.config.env.get(KEY).or_else(|| {
            harness_env
                .iter()
                .rev()
                .find(|(key, _)| key == KEY)
                .map(|(_, value)| value)
        });
        // AgentId and SeatName allow only ASCII alphanumerics, '.', '_' and '-'.
        let mut attributes = existing.cloned().unwrap_or_default();
        if !attributes.is_empty() {
            attributes.push(',');
        }
        if let Some(seat) = seat {
            attributes.push_str(&format!("atm.seat={seat},"));
        }
        attributes.push_str(&format!("atm.agent={id}"));
        // The last --setenv wins, without modifying the delegable grants.
        a.env(KEY, attributes);
    }
}

/// Keep the root bind's visible link hops. At the first path the /run tmpfs hides, put
/// the final file itself, even when /run normally supplies another file or directory link.
fn resolver_mount<'a>(masks: impl Iterator<Item = &'a Path> + Clone) -> Option<(PathBuf, PathBuf)> {
    let run = Path::new(SYSTEM_RUN);
    let mut entry = None;
    let mut missing_hop = false;
    let chain = inspect_link_chain(Path::new("/etc/resolv.conf"), |at, suffix| {
        if entry.is_none() {
            if at == run {
                entry = Some(suffix.clone());
            } else if masks.clone().any(|root| at.starts_with(root)) {
                missing_hop = true;
            }
        }
    })
    .ok()?;
    let suffix = entry?;
    // A parent step after entry may depend on directories that the tmpfs hides.
    if missing_hop || suffix.is_empty() || suffix.iter().any(|part| part == "..") {
        return None;
    }
    let dst = run.join(suffix.iter().collect::<PathBuf>());
    let masked = masks
        .into_iter()
        .any(|root| overlaps(root, &chain.target) || overlaps(root, &dst));
    (!masked).then_some((chain.target, dst))
}

/// Opens `path`, a checked canonical mount source, as an `O_PATH` descriptor, refusing it unless the object opened is
/// no link and still sits at `path` (a parent swapped for a link would put it elsewhere). From here on the box gets
/// that object, whatever is renamed or linked in at `path`. The descriptor is close-on-exec and never 0, 1 or 2, which
/// a launcher redirects. Also returns `(st_dev, st_ino)` of the opened object so the launcher can verify that the
/// mount point stays on the same inode.
fn pin_with_id(path: &Path) -> Result<(OwnedFd, (u64, u64)), SandboxError> {
    let io_err = |err| SandboxError::io(path, err);
    let moved = |why: String| SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: format!("{why} after it was checked"),
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)
        .map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    if meta.file_type().is_symlink() {
        return Err(moved("became a link".into()));
    }
    let id = (meta.dev(), meta.ino());
    let fd = OwnedFd::from(file);
    let at = fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).map_err(io_err)?;
    if at != path {
        return Err(moved(format!("moved to {}", at.display())));
    }
    if fd.as_raw_fd() > 2 {
        return Ok((fd, id));
    }
    // A copy is close-on-exec and numbered 3 or above (`F_DUPFD_CLOEXEC` from 3).
    Ok((fd.try_clone().map_err(io_err)?, id))
}

#[cfg(test)]
fn pin(path: &Path) -> Result<OwnedFd, SandboxError> {
    pin_with_id(path).map(|(fd, _)| fd)
}

/// Walks the mounts in exact `bwrap` order, modeling the visible mount tree so covered mounts drop out, and returns
/// `(host_path, box_mount_point)` for every protected mount (and watched intermediate directory) whose parent in the
/// box is a host bind that can detach on host rename:
/// - Under a host-writable bind (`Kind::BindFd`): every protected lock, git lock, mask, private tmpfs, empty-form
///   data file, seat overlay, and intermediate directory between the writable bind and the target.
/// - Under a host read-only bind (`Kind::RoBindFd`, such as agy's `~/.gemini/config/` or a `ro` grant holding a
///   hidden login): every hiding or overlaying child mount (`Tmpfs`, `SizedTmpfs`, `RoBindData`, or a `RoBindFd`
///   whose source differs from the host path, such as `/dev/null` or a seat MCP overlay), because a host rename
///   there detaches the mask/overlay and exposes the owner's hidden file. Also watch a writable reopen beneath a
///   read-only bind when it is an active entry beneath Git's read-only `worktrees/`.
///
/// `box_mount_point` is `Some(dst)` only when `dst` is itself a protected mount point in the final mount table
/// (`RoBindFd`, `Tmpfs`, `SizedTmpfs`, or `RoBindData`), and `None` for watched intermediate directories (such as
/// `<repo>/.git` or `~/.claude/bin`). On `IN_Q_OVERFLOW`, `atm-launcher` verifies only `Some(dst)` entries against
/// `/proc/<child_pid>/mountinfo` (moving an intermediate directory moves its leaf mounts, so checking the real mounts
/// catches folder moves without false-killing intact boxes).
///
/// Sibling directory binds are not watched: the box sees metadata replacements live through the
/// read-only directory, and Git may remove the entire sibling from the host.
fn collect_watch_paths<'a>(
    mounts: impl IntoIterator<Item = &'a Mount>,
    git_sibling_binds: &[PathBuf],
    git_worktrees_rw: &[PathBuf],
) -> Vec<(PathBuf, Option<PathBuf>)> {
    let mut active: Vec<(Kind, PathBuf, PathBuf)> = Vec::new();
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    for mount in mounts {
        if matches!(mount.kind, Kind::RemountRo | Kind::Dir | Kind::Symlink) {
            continue;
        }
        let is_protected = matches!(
            mount.kind,
            Kind::RoBindFd | Kind::Tmpfs | Kind::SizedTmpfs(_) | Kind::RoBindData(_)
        );
        let git_sibling = mount.kind == Kind::RoBindFd
            && mount.src == mount.dst
            && git_sibling_binds.contains(&mount.dst);
        if is_protected && !git_sibling {
            let mut cursor = mount.dst.clone();
            let mut is_leaf = true;
            while let Some((kind, root_src, root_dst)) = active
                .iter()
                .filter(|(_, _, dst)| cursor.starts_with(dst) && *dst != cursor)
                .max_by_key(|(_, _, dst)| dst.components().count())
            {
                let Ok(rel) = cursor.strip_prefix(root_dst) else {
                    break;
                };
                let target_host = root_src.join(rel);
                let host_parent_watched = match kind {
                    Kind::BindFd => true,
                    Kind::RoBindFd => {
                        if is_leaf {
                            !matches!(mount.kind, Kind::RoBindFd) || mount.src != target_host
                        } else {
                            git_worktrees_rw.contains(&cursor)
                        }
                    }
                    _ => false,
                };
                if !host_parent_watched {
                    break;
                }
                let mut host = root_src.clone();
                let mut boxed = root_dst.clone();
                for part in rel.components() {
                    host.push(part);
                    boxed.push(part);
                    if !out.iter().any(|(h, _)| h == &host) {
                        out.push((host.clone(), boxed.clone()));
                    }
                }
                cursor = root_dst.clone();
                is_leaf = false;
            }
        }
        active.retain(|(_, _, dst)| !dst.starts_with(&mount.dst));
        active.push((mount.kind, mount.src.clone(), mount.dst.clone()));
    }
    let protected_mounts: HashSet<&Path> = active
        .iter()
        .filter(|(kind, _, _)| {
            matches!(
                kind,
                Kind::RoBindFd | Kind::Tmpfs | Kind::SizedTmpfs(_) | Kind::RoBindData(_)
            )
        })
        .map(|(_, _, dst)| dst.as_path())
        .collect();
    out.into_iter()
        .map(|(host, boxed)| {
            let mount_point = protected_mounts.contains(boxed.as_path()).then_some(boxed);
            (host, mount_point)
        })
        .collect()
}

/// An inbox is new for each launch: a throwaway reusing an id must not see its predecessor's images.
fn prepare_image_inbox(state: &Path, inbox: &Path) -> Result<PathBuf, SandboxError> {
    let archive = Paths::at(state).message_images();
    let canonical_state = fs::canonicalize(state).map_err(|err| SandboxError::io(state, err))?;
    let canonical_archive =
        fs::canonicalize(&archive).map_err(|err| SandboxError::io(&archive, err))?;
    let forbidden = || SandboxError::ForbiddenPath {
        path: inbox.to_path_buf(),
        why: "image inbox must be directly inside the image archive, through no links".into(),
    };
    if inbox.parent() != Some(&archive)
        || canonical_archive != Paths::at(canonical_state).message_images()
    {
        return Err(forbidden());
    }
    let inbox = canonical_archive.join(inbox.file_name().ok_or_else(forbidden)?);
    clean_scratch(&inbox).map_err(|err| SandboxError::io(&inbox, err))?;
    DirBuilder::new()
        .mode(0o700)
        .create(&inbox)
        .map_err(|err| SandboxError::io(&inbox, err))?;
    Ok(inbox)
}

/// `remove_dir_all`, ignoring `NotFound`.
pub(crate) fn clean_scratch(scratch_dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(scratch_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Recreates `scratch_dir` empty (`0700`) with `tmp` and the `cargo-home` cache mountpoints inside.
fn prepare_scratch(scratch_dir: &Path) -> Result<(), SandboxError> {
    clean_scratch(scratch_dir).map_err(|err| SandboxError::io(scratch_dir, err))?;
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(0o700);
    for sub in std::iter::once("").chain(SCRATCH_DIRS) {
        let path = scratch_dir.join(sub);
        builder
            .create(&path)
            .map_err(|err| SandboxError::io(&path, err))?;
    }
    Ok(())
}

/// The writable binds plus every folder between one of them and a read-only lock below it, bound onto itself, sorted
/// shallowest first (stable). A lock nested below a writable mount can otherwise be bypassed by renaming a writable
/// folder above it away and creating a fresh one (`mv .git .git.old && mkdir -p .git/hooks`); only a mount point
/// resists rename (`EBUSY`).
/// Captured: bubblewrap 0.13.1 on Linux 7.3, 2026-12-02 (bypass confirmed by s3 and the chief).
fn pinned_shallowest_first(
    mut binds: Vec<(PathBuf, PathBuf)>,
    locks: &[(PathBuf, PathBuf)],
) -> Vec<(PathBuf, PathBuf)> {
    let roots = binds.clone();
    for (_, lock) in locks {
        for (root_src, root_dst) in &roots {
            let Ok(rel) = lock.strip_prefix(root_dst) else {
                continue;
            };
            let mut prefix = PathBuf::new();
            let mut parts = rel.components().peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() {
                    break;
                }
                prefix.push(part);
                push_unique(&mut binds, (root_src.join(&prefix), root_dst.join(&prefix)));
            }
        }
    }
    binds.sort_by_key(|(_, dst)| dst.components().count());
    binds
}

/// `<atm_bin dir>:<harness_bin dir>:<newest nvm node bin>:/usr/local/bin:/usr/bin:/bin`. `<atm_bin dir>` may be
/// `~/.cargo/bin`, where the box has only `atm`, rustup's proxies and, when a proxy links to it, `rustup`.
fn search_path(
    home: &Path,
    atm_bin: &Path,
    harness_bin: Option<&Path>,
) -> Result<String, SandboxError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for bin in std::iter::once(atm_bin).chain(harness_bin) {
        if let Some(parent) = bin.parent().filter(|p| !p.as_os_str().is_empty()) {
            push_unique(&mut entries, parent.to_path_buf());
        }
    }
    if let Some(node_bin) = newest_nvm_node_bin(home) {
        push_unique(&mut entries, node_bin);
    }
    for system in ["/usr/local/bin", "/usr/bin", "/bin"] {
        push_unique(&mut entries, PathBuf::from(system));
    }
    let parts = entries
        .iter()
        .map(|p| arg(p))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(parts.join(":"))
}

/// `~/.nvm/versions/node/v<highest>/bin`, when any exists (chief m690107).
/// Captured: nvm with only `v24.22.0` installed and `alias/default` = `lts/*` on this host, 2026-12-02.
fn newest_nvm_node_bin(home: &Path) -> Option<PathBuf> {
    let version = |name: &str| -> Option<Vec<u64>> {
        name.strip_prefix('v')?
            .split('.')
            .map(|n| n.parse().ok())
            .collect()
    };
    fs::read_dir(home.join(".nvm/versions/node"))
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let bin = entry.path().join("bin");
            Some((version(&name)?, bin)).filter(|(_, bin)| bin.is_dir())
        })
        .max()
        .map(|(_, bin)| bin)
}

/// Toolchain folders the box gets whole and read-only.
fn tool_trees(home: &Path) -> Vec<PathBuf> {
    TOOL_TREES
        .into_iter()
        .map(|tool| home.join(tool))
        .filter(|path| path.is_dir())
        .collect()
}

/// The mounts that give the box binaries and config files as they are on the host (chief m691039): each link hop the
/// box lacks recreated as that link, then the file the last hop leads to, read-only, or for a binary its whole package
/// folder (see [`package_dir`]). What the box already has (outside its tmpfs mounts, or inside a tool tree) is left.
/// Captured: bubblewrap 0.13.1, 2026-12-02 — binding again a link inside the bound `~/.nvm` fails ("Can't mount on
/// symlink destination", codex); `--ro-bind <link> <link>` gives the box a plain file (pi could not find its modules).
struct FileMounts<'a> {
    home: &'a Path,
    state: &'a Path,
    paths: &'a Paths,
    /// Canonical, as the package folders it is compared with are. See [`check_package_dir`].
    own_login: Option<PathBuf>,
    known_logins: Vec<PathBuf>,
    writable: Vec<PathBuf>,
    mutable_logins: Vec<PathBuf>,
    trees: Vec<PathBuf>,
    links: Vec<Mount>,
    files: Vec<Mount>,
}

impl<'a> FileMounts<'a> {
    fn new(home: &'a Path, state: &'a Path, paths: &'a Paths) -> Self {
        FileMounts {
            home,
            state,
            paths,
            own_login: None,
            known_logins: Vec::new(),
            writable: Vec::new(),
            mutable_logins: Vec::new(),
            trees: tool_trees(home),
            links: Vec::new(),
            files: Vec::new(),
        }
    }

    fn missing(&self, path: &Path) -> bool {
        hidden(path, self.home) && !self.trees.iter().any(|tree| path.starts_with(tree))
    }

    /// Adds `path`; `binary` mounts the package folder of what it leads to, which must not be a forbidden folder, and
    /// otherwise only that file.
    fn add(&mut self, path: &Path, binary: bool) -> Result<(), SandboxError> {
        self.add_chain(path, link_chain(path)?, binary)
    }

    fn add_chain(
        &mut self,
        path: &Path,
        chain: LinkChain,
        binary: bool,
    ) -> Result<(), SandboxError> {
        if binary {
            self.check_launch_state(path, &chain)?;
        }
        let from_writable = self.writable_chain(path, &chain);
        let file = match venv_root(&chain.target).filter(|_| binary) {
            Some(venv) if self.add_interpreter(&venv, from_writable)? => venv,
            _ if binary => package_dir(&chain.target),
            _ => chain.target,
        };
        let folders = chain.folder_hops.into_iter().filter(|_| binary);
        self.add_links(folders.chain(chain.hops), None);
        if self.missing(&file) {
            if binary {
                self.check_package_dir(&file)?;
            } else if !fs::symlink_metadata(&file).is_ok_and(|meta| meta.is_file()) {
                return Err(SandboxError::ForbiddenPath {
                    path: file,
                    why: "file mount source is not a regular file".into(),
                });
            }
            check_writable_source(from_writable, &file, &self.writable)?;
            // A source below a writable grant could be redirected after link_chain checked it.
            push_unique(&mut self.files, Mount::same(Kind::RoBindFd, file));
        }
        Ok(())
    }

    /// What a script in the Python venv `venv` runs under: the interpreter its `bin/python` leads to. One the box
    /// lacks (uv keeps its own under home) has its install folder mounted read-only, checked as both a package
    /// and an interpreter installation. Each link hop outside the venv is recreated; the hops inside come with
    /// the venv itself.
    /// `false`: `bin/python` is missing or leads nowhere, so this is no venv to complete and the plain package rule
    /// applies.
    fn add_interpreter(
        &mut self,
        venv: &Path,
        launch_from_writable: bool,
    ) -> Result<bool, SandboxError> {
        let python = venv.join("bin/python");
        let Ok(chain) = link_chain(&python) else {
            return Ok(false);
        };
        self.check_launch_state(&python, &chain)?;
        if self.missing(&chain.target) && !chain.target.starts_with(venv) {
            let from_writable = launch_from_writable || self.writable_chain(&python, &chain);
            let dir = self.interpreter_package(&chain.target, from_writable)?;
            push_unique(&mut self.files, Mount::same(Kind::RoBindFd, dir));
        }
        self.add_links(chain.folder_hops.into_iter().chain(chain.hops), Some(venv));
        Ok(true)
    }

    fn interpreter_package(
        &self,
        python: &Path,
        from_writable: bool,
    ) -> Result<PathBuf, SandboxError> {
        let dir = interpreter_dir(python);
        self.check_package_dir(&dir)?;
        check_writable_source(from_writable, &dir, &self.writable)?;
        check_interpreter_dir(python, &dir, self.home)?;
        Ok(dir)
    }

    fn launch_paths<'b>(
        &self,
        path: &'b Path,
        chain: &'b LinkChain,
    ) -> impl Iterator<Item = &'b Path> {
        std::iter::once(path)
            .chain(chain.link_paths())
            .chain(std::iter::once(chain.target.as_path()))
    }

    fn check_launch_state(&self, path: &Path, chain: &LinkChain) -> Result<(), SandboxError> {
        if self
            .launch_paths(path, chain)
            .any(|hop| hop.starts_with(self.state))
        {
            return Err(SandboxError::AgentState("contains a launch executable"));
        }
        Ok(())
    }

    fn writable_chain(&self, path: &Path, chain: &LinkChain) -> bool {
        self.launch_paths(path, chain).any(|hop| {
            self.writable
                .iter()
                .chain(&self.mutable_logins)
                .any(|root| hop.starts_with(root))
        })
    }

    fn add_links(
        &mut self,
        links: impl IntoIterator<Item = (PathBuf, PathBuf)>,
        skip: Option<&Path>,
    ) {
        for (link, value) in links {
            if self.missing(&link) && !skip.is_some_and(|root| link.starts_with(root)) {
                push_unique(&mut self.links, Mount::new(Kind::Symlink, value, link));
            }
        }
    }

    fn check_package_dir(&self, dir: &Path) -> Result<(), SandboxError> {
        check_package_dir(
            dir,
            self.home,
            self.paths,
            self.own_login.as_deref(),
            &self.known_logins,
        )
    }

    /// Links before files: a file mounted over a link's folder covers it, while a link made inside a read-only mount
    /// would fail.
    fn into_mounts(self) -> Vec<Mount> {
        self.links.into_iter().chain(self.files).collect()
    }
}

/// Mutable paths may only select extra mounts inside roots already granted writable.
/// A system binary already visible through the root bind does not select an extra mount.
fn check_writable_source(
    from_writable: bool,
    source: &Path,
    writable: &[PathBuf],
) -> Result<(), SandboxError> {
    if from_writable && !writable.iter().any(|root| source.starts_with(root)) {
        return Err(SandboxError::ForbiddenPath {
            path: source.to_path_buf(),
            why: "a writable path cannot mount outside its writable grants".into(),
        });
    }
    Ok(())
}

/// Whether `path` lies under one of the box's fresh tmpfs mounts (`/tmp`, `/run`, home) and so must be mounted to be
/// seen. Everything else is already visible through `--ro-bind / /`, and mounting it again fails when it is a link
/// (`bwrap: Can't mount on symlink destination`, e.g. `/usr/bin/sh`).
/// Captured: bubblewrap 0.13.1, 2026-12-02.
fn hidden(path: &Path, home: &Path) -> bool {
    path.starts_with("/tmp") || path.starts_with("/run") || path.starts_with(home)
}

fn host_var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn push_unique<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
    }
}

/// A path as one argv word; a path that is not UTF-8 is refused rather than mangled.
fn arg(path: &Path) -> Result<String, SandboxError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| SandboxError::ForbiddenPath {
            path: path.to_path_buf(),
            why: "path is not valid UTF-8".into(),
        })
}

/// One mount, kept as data so the order is decided before any descriptor is opened.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mount {
    kind: Kind,
    /// Used for binds and symlinks; opened as a descriptor for `RoBindFd` and `BindFd`.
    src: PathBuf,
    dst: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    RoBind,
    Bind,
    /// A read-only bind of the object `src` names when the command line is built (see [`pin`]).
    RoBindFd,
    /// A writable bind of the object `src` names when the command line is built (see [`pin`]).
    BindFd,
    /// A read-only file at `dst` holding the given text, copied from a pipe (`--ro-bind-data`).
    RoBindData(&'static str),
    /// A link at `dst` whose text is `src`.
    Symlink,
    Tmpfs,
    SizedTmpfs(usize),
    Dir,
    /// Makes the mount at `dst` read-only.
    /// Captured: bubblewrap 0.13.1, 2026-12-03 — `--tmpfs X --remount-ro X` gives `EROFS` in the box (identity plan,
    /// i2's notes).
    RemountRo,
    Dev,
    Proc,
}

impl Kind {
    fn flag(self) -> &'static str {
        match self {
            Kind::RoBind => "--ro-bind",
            Kind::Bind => "--bind",
            Kind::RoBindFd => "--ro-bind-fd",
            Kind::BindFd => "--bind-fd",
            Kind::RoBindData(_) => "--ro-bind-data",
            Kind::Symlink => "--symlink",
            Kind::Tmpfs | Kind::SizedTmpfs(_) => "--tmpfs",
            Kind::Dir => "--dir",
            Kind::RemountRo => "--remount-ro",
            Kind::Dev => "--dev",
            Kind::Proc => "--proc",
        }
    }
}

impl Mount {
    fn new(kind: Kind, src: impl Into<PathBuf>, dst: impl Into<PathBuf>) -> Mount {
        Mount {
            kind,
            src: src.into(),
            dst: dst.into(),
        }
    }

    fn same(kind: Kind, path: impl AsRef<Path>) -> Mount {
        Mount::new(kind, path.as_ref(), path.as_ref())
    }
}

struct Args(Vec<String>);

impl Args {
    fn flags(&mut self, words: &[&str]) {
        self.0.extend(words.iter().map(|w| (*w).to_owned()));
    }

    /// Adds `mount`; for a mount by descriptor, opens the descriptor, records its `(dev, ino)` in `pinned`, and
    /// keeps the descriptor in `fds`.
    fn mount(
        &mut self,
        mount: &Mount,
        fds: &mut Vec<OwnedFd>,
        pinned: &mut HashMap<PathBuf, (u64, u64)>,
    ) -> Result<(), SandboxError> {
        if let Kind::RoBindData(text) = mount.kind {
            return self.data(&mount.dst, text, fds);
        }
        if let Kind::SizedTmpfs(bytes) = mount.kind {
            self.0.extend(["--size".to_owned(), bytes.to_string()]);
        }
        if matches!(mount.kind, Kind::BindFd | Kind::RoBindFd) {
            // One descriptor per mount: `bwrap` closes each once it has used it.
            let (fd, id) = pin_with_id(&mount.src)?;
            if let Some(&prev) = pinned.get(&mount.src) {
                if prev != id {
                    return Err(SandboxError::ForbiddenPath {
                        path: mount.src.clone(),
                        why: "changed while mounts were being prepared".into(),
                    });
                }
            } else {
                pinned.insert(mount.src.clone(), id);
            }
            self.bind_fd(mount.kind, &mount.dst, &fd)?;
            fds.push(fd);
            return Ok(());
        }
        self.0.push(mount.kind.flag().to_owned());
        if matches!(mount.kind, Kind::Bind | Kind::RoBind | Kind::Symlink) {
            self.0.push(arg(&mount.src)?);
        }
        self.0.push(arg(&mount.dst)?);
        Ok(())
    }

    /// Best effort: an absent, unusable or concurrently replaced resolver must not fail a start.
    /// Only this file is bound, never its siblings. A host rename leaves running boxes on the
    /// pinned inode, so there is no resolver watch or change to lock monitoring.
    fn restore_resolver<'a>(
        &mut self,
        masks: impl Iterator<Item = &'a Path> + Clone,
        mounts: impl Iterator<Item = &'a Mount>,
        fds: &mut Vec<OwnedFd>,
    ) -> Option<()> {
        let (src, dst) = resolver_mount(masks)?;
        let run = Path::new(SYSTEM_RUN);
        // A tool, grant or seat mount under /run takes precedence over the optional file.
        if mounts.into_iter().any(|mount| {
            mount.dst != run && mount.dst.starts_with(run) && overlaps(&mount.dst, &dst)
        }) {
            return None;
        }
        let (fd, _) = pin_with_id(&src).ok()?;
        let file = fs::File::from(fd);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let fd = OwnedFd::from(file);
        self.bind_fd(Kind::RoBindFd, &dst, &fd).ok()?;
        fds.push(fd);
        Some(())
    }

    fn bind_fd(&mut self, kind: Kind, dst: &Path, fd: &OwnedFd) -> Result<(), SandboxError> {
        self.0.extend([
            kind.flag().to_owned(),
            fd.as_raw_fd().to_string(),
            arg(dst)?,
        ]);
        Ok(())
    }

    fn path(&mut self, flag: &str, path: &Path) -> Result<(), SandboxError> {
        self.0.extend([flag.to_owned(), arg(path)?]);
        Ok(())
    }

    /// A read-only file at `dst` holding `text`, which `bwrap` copies from a pipe kept in `fds`: no file on the host
    /// that a box could edit holds it.
    /// Captured: bubblewrap 0.13.1, 2026-12-03 — `--ro-bind-data FD DEST`.
    fn data(&mut self, dst: &Path, text: &str, fds: &mut Vec<OwnedFd>) -> Result<(), SandboxError> {
        let io_err = |err| SandboxError::io(dst, err);
        // Far smaller than a pipe's buffer, so the write never waits for `bwrap` to read.
        let (reader, mut writer) = io::pipe().map_err(io_err)?;
        writer.write_all(text.as_bytes()).map_err(io_err)?;
        drop(writer);
        let mut fd = OwnedFd::from(reader);
        if fd.as_raw_fd() <= 2 {
            fd = fd.try_clone().map_err(io_err)?;
        }
        self.0.extend([
            "--ro-bind-data".to_owned(),
            fd.as_raw_fd().to_string(),
            arg(dst)?,
        ]);
        fds.push(fd);
        Ok(())
    }

    fn env(&mut self, key: &str, value: String) {
        self.0
            .extend(["--setenv".to_owned(), key.to_owned(), value]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn directory_and_file_hops_each_count_as_writable_launch_sources() {
        let home = Path::new("/fixture/home");
        let paths = Paths::at("/fixture/state");
        let mut files = FileMounts::new(home, &paths.root, &paths);
        files.writable = vec![home.join("work")];
        let link = (home.join("work/tool"), PathBuf::from("destination"));
        let requested = home.join("bin/tool");
        let target = home.join("tools/bin/tool");
        for (hops, folder_hops, expected) in [
            (vec![], vec![], false),
            (vec![link.clone()], vec![], true),
            (vec![], vec![link], true),
        ] {
            let chain = LinkChain {
                hops,
                folder_hops,
                target: target.clone(),
            };
            assert_eq!(files.writable_chain(&requested, &chain), expected);
        }
    }

    #[test]
    fn a_mutable_login_source_is_not_itself_a_grant_at_its_host_path() {
        let home = Path::new("/fixture/home");
        let paths = Paths::at("/fixture/state");
        let mut files = FileMounts::new(home, &paths.root, &paths);
        let shared = home.join(SHARED_PI_LOGIN);
        files.mutable_logins = vec![shared.clone()];
        let path = shared.join("tool");
        let chain = LinkChain {
            target: path.clone(),
            folder_hops: vec![],
            hops: vec![],
        };
        let mutable = files.writable_chain(&path, &chain);
        assert!(mutable);
        assert!(check_writable_source(mutable, &path, &files.writable).is_err());
    }

    #[test]
    fn writable_launch_sources_cannot_add_package_roots_outside_their_grants() {
        let writable = [
            PathBuf::from("/fixture/work"),
            PathBuf::from("/fixture/tools"),
        ];
        for (from_writable, dir, ok) in [
            (true, "/fixture/work/pkg", true),
            (true, "/fixture/tools", true),
            (true, "/fixture/toolsmith", false),
            (true, "/fixture", false),
            (false, "/fixture/unrelated", true),
        ] {
            let checked = check_writable_source(from_writable, Path::new(dir), &writable);
            assert_eq!(checked.is_ok(), ok, "{dir}: {checked:?}");
        }
    }

    #[test]
    fn interpreter_layout_cannot_override_package_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let paths = Paths::at(home.join("state"));
        let mut files = FileMounts::new(&home, &paths.root, &paths);
        let work = home.join("work");
        let runtime = home.join("runtime");
        let python = runtime.join("bin/python3.12");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::create_dir_all(runtime.join("lib/python3.12")).unwrap();
        fs::copy("/usr/bin/sh", &python).unwrap();
        files.writable = vec![work];
        assert_eq!(files.interpreter_package(&python, false).unwrap(), runtime);
        assert!(matches!(files.interpreter_package(&python, true),
            Err(SandboxError::ForbiddenPath { why, .. }) if why.contains("outside its writable grants")));
        files.known_logins = vec![runtime];
        assert!(matches!(files.interpreter_package(&python, false),
            Err(SandboxError::ForbiddenPath { why, .. }) if why.contains("known harness login folder")));
    }

    #[test]
    fn own_login_exception_does_not_exempt_a_different_default_login() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let own = home.join(".claude");
        let other = own.join("other-account");
        fs::create_dir_all(&other).unwrap();
        symlink(&other, home.join(".codex")).unwrap();
        let paths = Paths::at(home.join("state"));
        let known: Vec<_> = default_login_roots(&home).collect();
        assert!(check_package_dir(&other, &home, &paths, Some(&own), &known).is_err());
        assert!(check_package_dir(&own.join("local"), &home, &paths, Some(&own), &known).is_ok());
    }

    #[test]
    fn pin_takes_only_the_object_at_the_checked_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("real/sub")).unwrap();
        symlink(root.join("real"), root.join("link")).unwrap();

        assert!(pin(&root.join("real/sub")).unwrap().as_raw_fd() > 2);

        for (path, why) in [
            (root.join("link"), "became a link"),
            (root.join("link/sub"), "moved to"),
        ] {
            match pin(&path) {
                Err(SandboxError::ForbiddenPath { why: got, .. }) => {
                    assert!(got.starts_with(why), "{}: {got}", path.display())
                }
                other => panic!("{}: {other:?}", path.display()),
            }
        }
    }
}

//! `update.install`: the owner has this daemon install one commit of main.
//!
//! Only the owner may ask. An agent is refused before anything of its request is read, whatever it may manage:
//! what `atmd` runs decides what every box is, so no grant reaches it. A scoped channel never arrives here: its
//! table of requests in `channel.rs` does not name this one. A channel with no `people` line is the owner, here
//! as everywhere.
//!
//! The request names one commit by its full id and nothing else about the build: the checkout is the one in the
//! owner's settings, never one the caller picks. The work is done by the updater (`crate::update`), started in a
//! systemd user unit of its own so that restarting this daemon does not stop it.

use super::{internal, invalid_params, refused, Caller, Daemon};
use crate::update::{Commit, Job, Layout, SERVICE, UNIT};
use atm_core::address::Address;
use atm_core::paths::Paths;
use atm_protocol::{code, UpdateInstallParams, UpdateStarted, WireError};
use serde::Deserialize;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// The `[update]` table of the owner's settings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The checkout whose main is installed.
    repo: PathBuf,
}

pub(super) fn install(
    d: &Daemon,
    caller: &Caller,
    p: UpdateInstallParams,
) -> Result<UpdateStarted, WireError> {
    let Caller::Person(_) = caller else {
        return Err(refused("only the owner can update atm"));
    };
    let commit: Commit = p.commit.parse().map_err(invalid_params)?;
    let notify = (p.notify.iter())
        .map(|name| told(name))
        .collect::<Result<Vec<_>, _>>()?;
    // One request at a time through the checks below; the updater's own lock covers the run.
    let _claim = d.claim("update").ok_or_else(running)?;
    let paths = &d.config().paths;
    let repo = repo(paths)?;
    // Before anything is started: a daemon that is not the service must never restart the one that is.
    require_service()?;
    let state = fs::canonicalize(&paths.root).map_err(internal)?;
    let layout = Layout::new(&state);
    layout.create().map_err(internal)?;
    match layout.try_lock().map_err(internal)? {
        // Released at once: the updater takes it for the whole run.
        Some(lock) => drop(lock),
        None => return Err(running()),
    }
    let log = layout.log(&commit);
    let job = Job {
        commit,
        state,
        repo,
        notify,
    };
    start(&job)?;
    Ok(UpdateStarted {
        commit: job.commit.to_string(),
        unit: UNIT.to_owned(),
        log: log.display().to_string(),
    })
}

fn running() -> WireError {
    WireError::new(code::CONFLICT, "an update is already running")
}

/// Someone to send the outcome to: an agent or a person.
fn told(name: &str) -> Result<Address, WireError> {
    match name.parse::<Address>().map_err(invalid_params)? {
        Address::Group(_) => Err(invalid_params("--notify takes an agent or a person")),
        address => Ok(address),
    }
}

/// The checkout named in the owner's settings. Read at each request, so setting it needs no restart.
fn repo(paths: &Paths) -> Result<PathBuf, WireError> {
    let path = paths.config();
    let unset = || {
        refused(format!(
            "set the checkout to install from in {}:\n[update]\nrepo = \"/path/to/the/checkout\"",
            paths.preferred_config().display()
        ))
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(unset()),
        Err(error) => return Err(internal(format!("{}: {error}", path.display()))),
    };
    // A TOML error can quote other settings on its line, such as credentials: say only where the file is.
    let invalid = |what: &str| refused(format!("{what} in {}", path.display()));
    let mut config: toml::Table = toml::from_str(&text).map_err(|_| invalid("invalid TOML"))?;
    let Some(update) = config.remove("update") else {
        return Err(unset());
    };
    let settings: Settings = update
        .try_into()
        .map_err(|_| invalid("invalid [update]: it takes one line, repo = \"...\","))?;
    if !settings.repo.is_absolute() {
        return Err(invalid("[update].repo must be an absolute path"));
    }
    fs::canonicalize(&settings.repo)
        .ok()
        .filter(|repo| repo.is_dir())
        .ok_or_else(|| invalid("[update].repo is not a folder"))
}

/// This daemon is the main process of the daemon's systemd user unit. A daemon run by hand or by a test is not,
/// and an update started from it would restart the owner's real daemon with whatever it had built.
fn require_service() -> Result<(), WireError> {
    let asked = Command::new("systemctl")
        .args(["--user", "show", "--property=MainPID", "--value", SERVICE])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| refused(format!("cannot ask systemd about {SERVICE}: {error}")))?;
    let main = String::from_utf8_lossy(&asked.stdout).trim().parse::<u32>();
    if asked.status.success() && main == Ok(std::process::id()) {
        Ok(())
    } else {
        Err(refused(format!(
            "this atmd is not the systemd user service {SERVICE}, so it cannot update itself"
        )))
    }
}

/// Starts the updater in its own systemd user unit. The unit is no child of this daemon and is in no control
/// group of its service, so it lives through the restart it asks for.
fn start(job: &Job) -> Result<(), WireError> {
    // The binary this daemon runs, as installed: the code that is known to work is the code that updates.
    let exe = std::env::current_exe().map_err(internal)?;
    if !exe.is_file() {
        // The path of a running binary that was replaced no longer names a file.
        return Err(refused(
            "the installed atmd was replaced since this daemon started; restart atmd, then update",
        ));
    }
    let mut command = Command::new("systemd-run");
    command.args(["--user", "--collect", "--quiet"]);
    command.arg(format!("--unit={UNIT}"));
    command.arg(format!("--description=atm update to {}", job.commit));
    // A unit gets the user manager's environment, not this daemon's. The updater finds git and cargo where the
    // daemon finds its own tools, and sets what each of its steps sees itself.
    if let Some(path) = std::env::var_os("PATH").and_then(|path| path.into_string().ok()) {
        command.arg(format!("--setenv=PATH={path}"));
    }
    command.arg("--").arg(exe).args(job.to_args());
    let ran = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|error| internal(format!("cannot run systemd-run: {error}")))?;
    if ran.status.success() {
        return Ok(());
    }
    // systemd names the unit when it already exists: an updater is still running.
    let why = String::from_utf8_lossy(&ran.stderr);
    let why = why.lines().next().unwrap_or("systemd-run failed");
    Err(WireError::new(
        code::CONFLICT,
        format!("cannot start the updater: {why}"),
    ))
}

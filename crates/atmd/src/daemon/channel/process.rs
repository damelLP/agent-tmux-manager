//! Channel config, output and process identity. Only the daemon holding the state lock writes these files.

use crate::{
    attachments::AttachmentRoot,
    fs_atomic, launcher,
    procid::{self, Held},
};
use atm_core::{id::ValidId, paths::Paths, procid::ProcId};
use atm_protocol::ChannelScope;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub(super) const STOP_GRACE: Duration = Duration::from_secs(10);
const LOG_KEEP: usize = 1024 * 1024;
const TAIL_BYTES: usize = 16 * 1024;
const RECORD_SUFFIX: &str = ".pid.json";
pub const CHILD_ARG: &str = "--channel-child";

type Specs = BTreeMap<ValidId, Spec>;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Spec {
    name: ValidId,
    pub(super) command: PathBuf,
    /// The standalone crate to rebuild on update, relative to the fetched checkout.
    build: Option<PathBuf>,
    #[serde(default)]
    pub(super) args: Vec<String>,
    /// The listed guests this channel may speak as. Without it or a scope, the channel acts as the owner.
    #[serde(default)]
    pub(super) people: Option<Vec<ValidId>>,
    pub(super) scope: Option<ChannelScope>,
    /// Whether this channel may have `atmd` update itself. Only for a channel that acts as the owner, and
    /// only when its settings say so: no other bridge can install anything.
    #[serde(default)]
    pub(super) update: bool,
    #[serde(default, rename = "box")]
    boxed: bool,
    folder: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    channel: Vec<Spec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyConfig {
    #[serde(default)]
    channel: Vec<Spec>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    boot: String,
    process: ProcId,
}

pub(super) struct Files {
    pub(super) paths: Paths,
    home: PathBuf,
    bwrap: PathBuf,
    /// The owner's login, which no `people` line may name.
    owner: Option<String>,
}

/// A session keeper, not the bridge executable itself. The keeper does not exit until its tree is gone.
pub(super) struct Process {
    child: Child,
    held: Option<Held>,
    pub(super) attachments: Option<AttachmentRoot>,
    /// Whether a failed pass over what a killed keeper left has been reported, so it is said once.
    reported: bool,
    /// When the next such pass may run, and how long the one after it then waits.
    next_pass: Option<Instant>,
    pause: Duration,
}

/// A pass reads all of `/proc` under the channels' lock, so it is not repeated at every poll: each pass that
/// leaves the keeper listed doubles the wait for the next, between these two.
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const MAX_PAUSE: Duration = Duration::from_secs(5);

impl Process {
    /// The keeper, by pid and start time. `None` only for a keeper that had already exited when it was started.
    pub(super) fn id(&self) -> Option<ProcId> {
        self.held.as_ref().map(Held::id)
    }

    /// The keeper's exit status, once it has exited and nothing of its tree is left.
    ///
    /// A keeper normally exits only when its whole tree has. One that is killed outright leaves the bridge
    /// running with no keeper above it, where `who` would take it for the owner. So before the keeper is
    /// reaped, what is left in its session is killed, a pass per call, and the keeper counts as running until a
    /// pass finds nothing left. All that time it stays listed for `who`, which refuses a caller in the session
    /// of a listed keeper that is not above it.
    ///
    /// A pass that fails says nothing about what is left, so the keeper stays listed then too, and `report`
    /// is given the first such error. Only a daemon that is `closing` reaps the keeper regardless: it is
    /// about to forget every keeper anyway, and must not wait on a pass that may never succeed.
    ///
    /// A process that SIGKILL does not end (one stuck inside the kernel) is found by every pass. The keeper
    /// then stays listed, and a stop of the channel or of the daemon waits for it, as both wait for a live
    /// keeper whose tree does not end.
    pub(super) fn try_wait(
        &mut self,
        closing: bool,
        report: impl FnOnce(io::Error),
    ) -> io::Result<Option<ExitStatus>> {
        let now = Instant::now();
        self.try_wait_swept(procid::kill_left_by_unreaped, now, closing, report)
    }

    fn try_wait_swept(
        &mut self,
        sweep: impl FnOnce(u32) -> io::Result<usize>,
        now: Instant,
        closing: bool,
        report: impl FnOnce(io::Error),
    ) -> io::Result<Option<ExitStatus>> {
        let Some(held) = &self.held else {
            return self.child.try_wait();
        };
        let waiting = !closing && self.next_pass.is_some_and(|at| now < at);
        let left = match held.exited(Duration::ZERO) {
            Ok(false) => return Ok(None),
            Ok(true) if waiting => return Ok(None),
            Ok(true) => sweep(held.id().pid),
            Err(error) => Err(error),
        };
        match left {
            Ok(0) => return self.child.try_wait(),
            Err(_) if closing => return self.child.try_wait(),
            Ok(_) => {}
            Err(error) => {
                if !std::mem::replace(&mut self.reported, true) {
                    report(io::Error::other(format!(
                        "cannot tell whether its keeper and what the keeper started are gone \
                         ({error}); the keeper stays listed until that can be told"
                    )));
                }
            }
        }
        // Something may be left: the keeper stays listed, and the next pass waits longer than this one did.
        self.next_pass = Some(now + self.pause);
        self.pause = (self.pause * 2).min(MAX_PAUSE);
        Ok(None)
    }

    pub(super) fn stop(&mut self) -> io::Result<()> {
        if let Some(held) = &self.held {
            return held.signal(libc::SIGTERM);
        }
        // A pidfd could not be opened, or the keeper was too short-lived to need one.
        if self.child.try_wait()?.is_none() {
            // SAFETY: only we reap this child (atmd sets SIGCHLD to SIG_DFL); its pid is still ours.
            if unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) } < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

impl Files {
    pub(super) fn new(paths: Paths, home: PathBuf, bwrap: PathBuf) -> Self {
        Self {
            paths,
            home,
            bwrap,
            owner: crate::procid::own_login(),
        }
    }

    pub(super) fn legacy_config_path(&self) -> PathBuf {
        self.paths.root.join("channels.toml")
    }

    pub(super) fn read_config(&self, config: &Path) -> io::Result<Specs> {
        let legacy = self.legacy_config_path();
        let owner = self.owner.as_deref();
        let mut specs = read_specs(config, false, owner, &self.paths, &self.home)?;
        for (name, spec) in read_specs(&legacy, true, owner, &self.paths, &self.home)? {
            if specs.insert(name.clone(), spec).is_some() {
                return Err(io::Error::other(format!(
                    "duplicate channel '{name}' in {} and {}",
                    config.display(),
                    legacy.display()
                )));
            }
        }
        Ok(specs)
    }

    fn dir(&self) -> PathBuf {
        self.paths.root.join("channels")
    }

    fn check_dir(&self, create: bool) -> io::Result<()> {
        let dir = self.dir();
        if create {
            match DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
        }
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(at(&dir, "expected a directory"));
        }
        Ok(())
    }

    pub(super) fn log(&self, name: &ValidId) -> PathBuf {
        self.dir().join(format!("{name}.log"))
    }

    fn log_open(&self, name: &ValidId, options: &mut OpenOptions) -> io::Result<File> {
        let log = self.log(name);
        let file = options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&log)?;
        if !file.metadata()?.is_file() {
            return Err(at(&log, "expected a regular file"));
        }
        Ok(file)
    }

    fn trim_log(&self, name: &ValidId) -> io::Result<()> {
        let mut file = self.log_open(
            name,
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
        )?;
        if file.metadata()?.len() > LOG_KEEP as u64 {
            let kept = tail_bytes(&mut file, LOG_KEEP)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&kept)?;
            file.set_len(kept.len() as u64)?;
        }
        Ok(())
    }

    pub(super) fn tail(&self, name: &ValidId, count: usize) -> io::Result<Vec<String>> {
        self.check_dir(false)
            .and_then(|()| {
                let mut file = self.log_open(name, OpenOptions::new().read(true))?;
                let bytes = tail_bytes(&mut file, TAIL_BYTES)?;
                let text = String::from_utf8_lossy(&bytes);
                let mut lines: Vec<_> = text.lines().rev().take(count).map(str::to_owned).collect();
                lines.reverse();
                Ok(lines)
            })
            .or_else(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    Ok(Vec::new())
                } else {
                    Err(e)
                }
            })
    }

    pub(super) fn report(&self, name: &ValidId, error: io::Error) {
        let line = format!("atmd: channel {name}: {error}");
        // Log it where show/list can explain why the channel is not running. If its log is the
        // problem, report to the daemon's stderr instead.
        if self
            .check_dir(false)
            .and_then(|()| {
                let mut log = self.log_open(name, OpenOptions::new().append(true).create(true))?;
                writeln!(log, "{line}")
            })
            .is_err()
        {
            eprintln!("{line}");
        }
    }

    fn record(&self, name: &ValidId) -> PathBuf {
        self.dir().join(format!("{name}{RECORD_SUFFIX}"))
    }

    pub(super) fn forget(&self, name: &ValidId) -> io::Result<()> {
        let path = self.record(name);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(at(&path, e)),
        }
    }

    fn previous(&self, name: &ValidId, boot: &str) -> io::Result<Option<Held>> {
        let path = self.record(name);
        let record: Record = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| at(&path, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(at(&path, e)),
        };
        if record.boot == boot {
            Held::open(record.process)
        } else {
            Ok(None)
        }
    }

    /// Recover all records, even for channels removed from the config. Ask all keepers to stop
    /// together; they do the TERM, grace and KILL of their trees. A record we cannot recover stays
    /// in place and fences out new starts.
    pub(super) fn recover(&self) -> io::Result<()> {
        match self.check_dir(false) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        }
        let boot = boot_id()?;
        let mut pending = Vec::new();
        for entry in fs::read_dir(self.dir())? {
            let entry = entry?;
            let file = entry.file_name();
            let Some(name) = file
                .to_str()
                .and_then(|n| n.strip_suffix(RECORD_SUFFIX))
                .and_then(|n| n.parse::<ValidId>().ok())
            else {
                continue;
            };
            let result = match self.previous(&name, &boot) {
                Ok(Some(held)) => {
                    if let Err(e) = held.signal(libc::SIGTERM) {
                        self.report(&name, e);
                    }
                    pending.push((name, held));
                    continue;
                }
                Ok(None) => self.forget(&name),
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                self.report(&name, e);
            }
        }
        // Do not kill the keeper: it must remain alive until even the last adopted child is gone.
        let deadline = Instant::now() + STOP_GRACE + Duration::from_secs(1);
        for (name, held) in pending {
            let result = match held.exited(deadline.saturating_duration_since(Instant::now())) {
                Ok(true) => self.forget(&name),
                Ok(false) => Err(io::Error::other("previous channel tree has not stopped")),
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                self.report(&name, e);
            }
        }
        Ok(())
    }

    pub(super) fn spawn(&self, spec: &Spec) -> io::Result<Process> {
        let name = &spec.name;
        self.check_dir(true)?;
        let boot = boot_id()?;
        if self.previous(name, &boot)?.is_some() {
            return Err(io::Error::other(
                "previous channel process is still running",
            ));
        }
        self.trim_log(name)?;
        let log = self.log_open(name, OpenOptions::new().append(true))?;
        // The helper stays as the bridge's session keeper so it can drain children even after atmd dies.
        let mut command = Command::new("/proc/self/exe");
        command.arg(CHILD_ARG);
        let mut attachments = None;
        let mut fds = Vec::new();
        if spec.boxed {
            let folder = spec
                .folder
                .as_deref()
                .ok_or_else(|| io::Error::other("box = true requires folder"))?;
            // The keeper inherits this PATH and cwd; resolve the CLI it would find there.
            let atm_bin = super::super::start::on_path("atm", Some(&self.home))
                .ok_or_else(|| io::Error::other("atm executable not found on PATH"))?;
            let prepared = atm_sandbox::prepare_channel(&atm_sandbox::ChannelSpec {
                bwrap_program: &self.bwrap,
                host_home: &self.home,
                paths: &self.paths,
                atm_bin: &atm_bin,
                folder,
                command: &spec.command,
                args: &spec.args,
            })
            .map_err(io::Error::other)?;
            attachments = Some(AttachmentRoot::new(folder.to_path_buf(), prepared.folder));
            command.args(prepared.argv);
            fds = prepared.fds;
        } else {
            command.arg(&spec.command).args(&spec.args);
        }
        if spec.boxed {
            // The keeper passes the mount descriptors on to bwrap, which consumes them before exec.
            launcher::inherit(&mut command, fds.iter().map(AsRawFd::as_raw_fd).collect());
        }
        command
            .current_dir(&self.home)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        for (key, _) in std::env::vars_os() {
            if key.as_bytes().starts_with(b"ATM_") {
                command.env_remove(key);
            }
        }
        // Preserve daemon selection, not the inherited string (a relative override would be
        // wrong in the bridge's cwd). A daemon using HOME's default state sets no override.
        if std::env::var_os("ATM_CORE_HOME").is_some_and(|root| !root.is_empty()) {
            command.env("ATM_CORE_HOME", &self.paths.root);
        }
        if std::env::var_os("HOME").is_some_and(|home| Path::new(&home).is_relative()) {
            command.env("HOME", &self.home);
        }
        let mut process = Process {
            child: command.spawn()?,
            held: None,
            attachments,
            reported: false,
            next_pass: None,
            pause: FIRST_PAUSE,
        };
        drop(fds);
        drop(command);
        // If atmd dies between spawn and committing this record, recovery cannot find the keeper.
        // Keep the window small by recording it immediately after spawn.
        let saved = (|| {
            process.held = Held::open_pid(process.child.id())?;
            if let Some(held) = &process.held {
                let record = Record {
                    boot,
                    process: held.id(),
                };
                fs_atomic::write_private(&self.record(name), &serde_json::to_vec(&record)?)?;
            } else if process.child.try_wait()?.is_none() {
                return Err(io::Error::other("cannot identify the channel keeper"));
            }
            Ok(())
        })();
        if let Err(error) = saved {
            // Drain the keeper's tree before allowing another attempt, even when the record failed.
            let _ = process.stop();
            let _ = process.child.wait();
            return Err(error);
        }
        Ok(process)
    }
}

#[derive(Debug)]
pub(crate) struct UpdateChannel {
    pub name: ValidId,
    pub command: PathBuf,
    pub build: Option<PathBuf>,
}

pub(crate) fn update_channels(paths: &Paths, home: &Path) -> io::Result<Vec<UpdateChannel>> {
    Files::new(paths.clone(), home.to_path_buf(), PathBuf::new())
        .read_config(&paths.config())
        .map(|specs| {
            specs
                .into_iter()
                .map(|(name, spec)| UpdateChannel {
                    name,
                    command: spec.command,
                    build: spec.build,
                })
                .collect()
        })
}

fn read_specs(
    path: &Path,
    strict_top_level: bool,
    owner: Option<&str>,
    paths: &Paths,
    home: &Path,
) -> io::Result<Specs> {
    let state = &paths.root;
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Specs::new()),
        Err(e) => return Err(at(path, e)),
    };
    let parse_error = |e| at(path, e);
    let channels = if strict_top_level {
        toml::from_str::<LegacyConfig>(&contents)
            .map_err(parse_error)?
            .channel
    } else {
        toml::from_str::<Config>(&contents)
            .map_err(parse_error)?
            .channel
    };
    let mut specs = Specs::new();
    for spec in channels {
        let name = spec.name.clone();
        if !spec.command.is_absolute() {
            return Err(at(path, format!("{name}: command must be absolute")));
        }
        if spec.command.as_os_str().as_bytes().contains(&0)
            || spec.args.iter().any(|arg| arg.contains('\0'))
        {
            return Err(at(
                path,
                format!("{name}: command and args cannot contain NUL"),
            ));
        }
        if spec.boxed {
            let folder = spec
                .folder
                .as_deref()
                .ok_or_else(|| at(path, format!("{name}: box = true requires folder")))?;
            atm_sandbox::check_channel_folder_location(folder, home, paths)
                .map_err(|e| at(path, format!("{name}: {e}")))?;
            if spec.scope.is_none() && spec.people.is_none() {
                return Err(at(
                    path,
                    format!(
                        "{name}: box = true requires scope = 'speaks-for-owner' or a people line"
                    ),
                ));
            }
        }
        if let Some(build) = &spec.build {
            let valid = build.strip_prefix("crates/channels").is_ok_and(|sub| {
                sub.components().next().is_some()
                    && build
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
            });
            if !valid || build.as_os_str().as_bytes().contains(&0) {
                return Err(at(path, format!("{name}: build must name a relative crate below crates/channels/ with no '..'")));
            }
            let canonical_state = state.canonicalize().unwrap_or_else(|_| state.to_path_buf());
            if spec.command.file_name().is_none()
                || spec
                    .command
                    .components()
                    .any(|part| part == Component::ParentDir)
            {
                return Err(at(
                    path,
                    format!("{name}: build command must name a file with no '..'"),
                ));
            }
            // Starting an unmanaged channel never writes its command. A managed command is an
            // install destination: reject state itself, including through a symlinked ancestor.
            if spec.command.starts_with(state)
                || spec.command.starts_with(&canonical_state)
                || spec.command.ancestors().any(|p| {
                    p.canonicalize()
                        .is_ok_and(|p| p.starts_with(&canonical_state))
                })
            {
                return Err(at(
                    path,
                    format!("{name}: build command cannot be inside the atm state folder"),
                ));
            }
        }
        // The people line can name guests only. Speaking for the owner is a separate grant.
        if let Some(owner) = owner.filter(|owner| {
            let named = |person: &ValidId| person.as_str() == *owner;
            spec.people.iter().flatten().any(named)
        }) {
            return Err(at(
                path,
                format!(
                    "{name}: people cannot name the owner ({owner}); only a channel with no people line \
                     acts as the owner"
                ),
            ));
        }
        if spec.update && spec.scope.is_some() {
            return Err(at(
                path,
                format!("{name}: scope = 'speaks-for-owner' cannot be used with update = true"),
            ));
        }
        if spec.update && spec.people.is_some() {
            return Err(at(
                path,
                format!(
                    "{name}: update = true is for a channel that acts as the owner; one with a people line \
                     cannot update atm"
                ),
            ));
        }
        if specs.insert(name.clone(), spec).is_some() {
            return Err(at(path, format!("duplicate channel '{name}'")));
        }
    }
    Ok(specs)
}

fn at(path: &Path, message: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {message}", path.display()))
}

fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

fn tail_bytes(file: &mut File, limit: usize) -> io::Result<Vec<u8>> {
    let size = file.metadata()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(limit as u64)))?;
    let mut bytes = Vec::new();
    file.take(limit as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELAY: &str = "[[channel]]\nname = 'relay'\ncommand = '/bin/sh'\nargs = ['-c', 'exit']\n";
    const OTHER: &str = "[[channel]]\nname = 'other'\ncommand = '/bin/sh'\n";

    fn load(config: Option<&str>, legacy: Option<&str>) -> io::Result<Specs> {
        let dir = tempfile::tempdir().unwrap();
        for (name, contents) in [("config.toml", config), ("channels.toml", legacy)] {
            if let Some(contents) = contents {
                fs::write(dir.path().join(name), contents).unwrap();
            }
        }
        let paths = Paths::at(dir.path());
        let config = paths.config();
        Files::new(paths, dir.path().into(), PathBuf::new()).read_config(&config)
    }

    #[test]
    fn boxed_channels_require_a_safe_folder_and_a_restricted_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let state = data.join("state");
        let folder = home.join("relay");
        let sensitive = home.join(".ssh");
        for dir in [&state, &folder, &sensitive] {
            fs::create_dir_all(dir).unwrap();
        }
        let paths = Paths::at(&state);
        let config = paths.config();
        let files = Files::new(paths, home.clone(), PathBuf::new());
        let load = |lines: &str| {
            fs::write(&config, format!("{RELAY}{lines}")).unwrap();
            files.read_config(&config)
        };
        assert!(load("box = false\n").is_ok());
        let error = load("box = true\npeople = []\n").unwrap_err();
        assert!(error.to_string().ends_with("box = true requires folder"));
        for bad in [
            &home,
            &sensitive,
            &data,
            &state,
            &config,
            &home.join("../relay"),
            &PathBuf::from("relative"),
        ] {
            let lines = format!("box = true\npeople = []\nfolder = '{}'\n", bad.display());
            assert!(load(&lines).is_err(), "accepted {bad:?}");
        }
        let lines = format!("box = true\nfolder = '{}'\n", folder.display());
        let error = load(&lines).unwrap_err();
        assert!(error
            .to_string()
            .ends_with("box = true requires scope = 'speaks-for-owner' or a people line"));
        assert!(load(&format!("{lines}people = []\n")).is_ok());
        assert!(load(&format!("{lines}scope = 'speaks-for-owner'\n")).is_ok());
    }

    #[test]
    fn build_requires_a_relative_channel_crate() {
        for build in [
            "",
            "/crates/channels/relay",
            "crates/channels",
            "crates/channels/../relay",
            "crates/relay",
        ] {
            let config = format!("{RELAY}build = '{build}'\n");
            let error = load(Some(&config), None).unwrap_err().to_string();
            assert!(
                error.contains("relay: build must name a relative crate below crates/channels/"),
                "{error}"
            );
        }
        let config = format!("{RELAY}build = 'crates/channels/relay'\n");
        let specs = load(Some(&config), None).unwrap();
        assert_eq!(
            specs.values().next().unwrap().build.as_deref(),
            Some(Path::new("crates/channels/relay"))
        );
    }

    #[test]
    fn build_commands_cannot_be_in_state_even_through_parent_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let alias = dir.path().join("alias");
        fs::create_dir(&state).unwrap();
        std::os::unix::fs::symlink(&state, &alias).unwrap();
        let files = Files::new(Paths::at(&state), dir.path().into(), PathBuf::new());
        let path = state.join("config.toml");
        for parent in [state, alias] {
            let command = parent.join("not-yet-created/relay");
            fs::write(&path, format!("[[channel]]\nname = 'relay'\ncommand = '{}'\nbuild = 'crates/channels/relay'\n", command.display())).unwrap();
            let error = files.read_config(&path).unwrap_err().to_string();
            assert!(
                error.contains("relay: build command cannot be inside the atm state folder"),
                "{error}"
            );
        }
    }

    /// A stand-in keeper that has exited and is not reaped.
    fn dead_keeper() -> Process {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let held = Held::open_pid(child.id()).unwrap();
        child.kill().unwrap();
        let exited = held.as_ref().unwrap().exited(Duration::from_secs(60));
        assert!(exited.unwrap());
        Process {
            child,
            held,
            attachments: None,
            reported: false,
            next_pass: None,
            pause: FIRST_PAUSE,
        }
    }

    fn failed() -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(libc::EMFILE))
    }

    #[test]
    fn a_dead_keeper_stays_listed_until_a_pass_finds_nothing_left() {
        // The pass over what the keeper left is handed in, and so is the time.
        let mut process = dead_keeper();
        let start = Instant::now();
        let mut said = Vec::new();
        let mut passes = 0;
        let mut poll = |swept: io::Result<usize>, ms: u64, closing: bool| {
            let sweep = |_| {
                passes += 1;
                swept
            };
            let now = start + Duration::from_millis(ms);
            let report = |error: io::Error| said.push(error.to_string());
            let reaped = process.try_wait_swept(sweep, now, closing, report);
            (reaped.unwrap().is_none(), passes, said.len())
        };

        // Something is left: listed. A pass that fails cannot tell: listed too, and said once.
        assert_eq!(poll(Ok(2), 0, false), (true, 1, 0));
        // The next pass waits 100 ms, the one after that 200 ms, and so on: polls in between run none.
        assert_eq!(poll(Ok(0), 99, false), (true, 1, 0));
        assert_eq!(poll(failed(), 100, false), (true, 2, 1));
        assert_eq!(poll(Ok(0), 299, false), (true, 2, 1));
        assert_eq!(poll(failed(), 300, false), (true, 3, 1));
        assert_eq!(poll(Ok(0), 699, false), (true, 3, 1));
        // Nothing is left: reaped, and no longer listed.
        assert_eq!(poll(Ok(0), 700, false), (false, 4, 1));
        assert!(
            said[0].contains("the keeper stays listed until that can be told"),
            "{said:?}"
        );
    }

    #[test]
    fn the_wait_between_passes_stops_growing_at_five_seconds() {
        let mut process = dead_keeper();
        let mut now = Instant::now();
        for _ in 0..12 {
            let listed = process.try_wait_swept(|_| Ok(1), now, false, |_| {});
            assert!(listed.unwrap().is_none());
            now = process.next_pass.unwrap();
        }
        assert_eq!(process.pause, MAX_PAUSE);
        assert_eq!(process.next_pass, Some(now));
        process.child.wait().unwrap();
    }

    #[test]
    fn a_closing_daemon_does_not_wait_for_a_pass_and_reaps_when_it_fails() {
        let mut process = dead_keeper();
        let now = Instant::now();
        let listed = process.try_wait_swept(|_| Ok(1), now, false, |_| {});
        assert!(listed.unwrap().is_none());
        // Still inside the wait: a closing daemon runs the pass all the same, and reaps though it failed.
        let reaped = process.try_wait_swept(|_| failed(), now, true, |_| {});
        assert!(reaped.unwrap().is_some());
    }

    #[test]
    fn a_people_line_scopes_a_channel_and_no_line_does_not() {
        let people = |line: &str| {
            let relay: ValidId = "relay".parse().unwrap();
            load(Some(&format!("{RELAY}{line}")), None).map(|specs| specs[&relay].people.clone())
        };
        let ids = |names: &[&str]| {
            names
                .iter()
                .map(|n| n.parse().unwrap())
                .collect::<Vec<ValidId>>()
        };
        assert_eq!(people("").unwrap(), None);
        assert_eq!(people("people = []\n").unwrap(), Some(Vec::new()));
        assert_eq!(
            people("people = ['ada', 'grace']\n").unwrap(),
            Some(ids(&["ada", "grace"]))
        );
        // A bare name each, in a list: nothing here stands for "everyone".
        for bad in [
            "people = ['@ada']\n",
            "people = ['a b']\n",
            "people = 'ada'\n",
            "people = 'all'\n",
            "people = true\n",
        ] {
            assert!(people(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn owner_voice_is_opt_in_and_cannot_update() {
        let scope = |lines: &str| {
            load(Some(&format!("{RELAY}{lines}")), None)
                .map(|specs| specs.values().next().unwrap().scope)
        };
        assert_eq!(scope("").unwrap(), None);
        let voice = "scope = 'speaks-for-owner'\n";
        assert_eq!(scope(voice).unwrap(), Some(ChannelScope::SpeaksForOwner));
        assert_eq!(
            scope(&format!("{voice}people = ['ada']\nupdate = false\n")).unwrap(),
            Some(ChannelScope::SpeaksForOwner)
        );
        for bad in ["scope = 'owner'", "scope = true", "scope = ''"] {
            assert!(scope(bad).is_err(), "{bad}");
        }
        for people in ["", "people = []\n", "people = ['ada']\n"] {
            let error = scope(&format!("{voice}{people}update = true\n")).unwrap_err();
            assert!(error
                .to_string()
                .ends_with("scope = 'speaks-for-owner' cannot be used with update = true"));
        }
    }

    #[test]
    fn only_a_channel_that_acts_as_the_owner_can_be_marked_for_updates() {
        let mark = |line: &str| {
            let config = format!("{RELAY}{line}");
            load(Some(&config), None).map(|specs| specs.values().next().unwrap().update)
        };
        // Not unless its settings say so.
        assert!(!mark("").unwrap());
        assert!(!mark("update = false\n").unwrap());
        assert!(mark("update = true\n").unwrap());
        assert!(mark("update = 'yes'\n").is_err());
        // A channel held to people is not the owner: with any people line, also an empty one.
        for people in ["people = ['grace']\n", "people = []\n"] {
            let error = mark(&format!("{people}update = true\n"))
                .unwrap_err()
                .to_string();
            assert!(
                error.ends_with(
                    "relay: update = true is for a channel that acts as the owner; one with a people line \
                     cannot update atm"
                ),
                "{error}"
            );
            assert!(!mark(&format!("{people}update = false\n")).unwrap());
        }
    }

    #[test]
    fn a_people_line_cannot_name_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, format!("{RELAY}people = ['grace', 'ada']\n")).unwrap();
        for strict in [false, true] {
            let paths = Paths::at(dir.path());
            let error = read_specs(&path, strict, Some("ada"), &paths, dir.path())
                .unwrap_err()
                .to_string();
            assert!(
                error.ends_with("relay: people cannot name the owner (ada); only a channel with no people line acts as the owner"),
                "{error}"
            );
            assert!(read_specs(&path, strict, Some("someone-else"), &paths, dir.path()).is_ok());
            assert!(read_specs(&path, strict, None, &paths, dir.path()).is_ok());
        }
    }

    #[test]
    fn both_files_are_optional() {
        assert!(load(None, None).unwrap().is_empty());
        let shared = load(Some(RELAY), None).unwrap();
        assert_eq!(shared.len(), 1);
        let relay = &shared[&"relay".parse::<ValidId>().unwrap()];
        assert_eq!(relay.command, Path::new("/bin/sh"));
        assert_eq!(relay.args, ["-c", "exit"]);
        assert_eq!(load(None, Some(RELAY)).unwrap(), shared);
    }

    #[test]
    fn loads_channels_from_both_files() {
        let channels = load(Some(RELAY), Some(OTHER)).unwrap();
        let names: Vec<_> = channels.keys().map(ToString::to_string).collect();
        assert_eq!(names, ["other", "relay"]);
    }

    #[test]
    fn duplicate_channel_across_files_names_both() {
        let error = load(Some(RELAY), Some(RELAY)).unwrap_err().to_string();
        for part in [
            "duplicate channel 'relay'",
            "/config.toml",
            "/channels.toml",
        ] {
            assert!(error.contains(part), "{error}");
        }
    }

    #[test]
    fn only_shared_config_ignores_other_top_level_keys() {
        let other_keys = "future = true\n[transcribe]\ncommand = 'example'\n[other]\nkey = 42\n";
        assert!(load(Some(other_keys), None).unwrap().is_empty());
        assert_eq!(
            load(Some(&format!("{other_keys}{RELAY}")), None).unwrap(),
            load(Some(RELAY), None).unwrap()
        );
        let error = load(None, Some(other_keys)).unwrap_err().to_string();
        assert!(
            error.contains("/channels.toml:") && error.contains("unknown field"),
            "{error}"
        );
    }

    #[test]
    fn invalid_entries_name_their_file() {
        let cases = [
            (format!("{RELAY}unknown = true\n"), "unknown field"),
            (
                RELAY.replace("/bin/sh", "relative"),
                "command must be absolute",
            ),
            (
                RELAY.replace("'/bin/sh'", r#""/bin/sh\u0000""#),
                "cannot contain NUL",
            ),
            (
                RELAY.replace("'exit'", r#""exit\u0000""#),
                "cannot contain NUL",
            ),
            (format!("{RELAY}{RELAY}"), "duplicate channel 'relay'"),
        ];
        for (contents, reason) in &cases {
            for (config, legacy, file) in [
                (Some(contents.as_str()), None, "/config.toml:"),
                (None, Some(contents.as_str()), "/channels.toml:"),
            ] {
                let error = load(config, legacy).unwrap_err().to_string();
                assert!(error.contains(file) && error.contains(reason), "{error}");
            }
        }
    }
}

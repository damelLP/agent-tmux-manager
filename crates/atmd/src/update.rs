//! Self-update: the owner has `atmd` install one commit of main, and `atmd` puts the old binaries back if the
//! new ones do not come up.
//!
//! Two processes take part. The daemon answers `update.install` (`daemon/update.rs`): it checks who asks and what
//! for, and starts the updater in a systemd user unit of its own, which a restart of the daemon's unit does not
//! stop. The updater is this same installed `atmd`, run with [`RUN_ARG`]: the binaries on disk are replaced by
//! rename, so it keeps running the code it started with, and the rollback is always the old, known code.
//!
//! The snapshot, staging and backups are under [`Layout`], where no box can write. Installation only replaces
//! the binaries beside the updater and the opted-in bridge commands from the owner's settings.

mod bridges;
pub(crate) mod mirror;
mod run;

use crate::fs_atomic;
use atm_core::{address::Address, id::ValidId, paths::Paths};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant};

/// The first argument of the updater: `atmd --update-run COMMIT STATE REPO [NOTIFY]...`.
pub const RUN_ARG: &str = "--update-run";
/// The staged atmd's one-shot owner-start validation, without a listener or launcher.
#[doc(hidden)]
pub const CHECK_SEATS_ARG: &str = "--check-seats";
/// The updater and staged binary may come from different commits. An updater asks for v2 explicitly;
/// without that request, check-only stdout stays a JSON array of blocking refusals.
#[doc(hidden)]
pub const CHECK_SEATS_REPORT: &str = "ATM_SEAT_PREFLIGHT_REPORT";

/// Both the preflight's temporary settings and its report must live outside the live state tree.
pub(crate) fn check_tmp(state: &Path) -> io::Result<PathBuf> {
    let tmp = Path::new("/tmp").canonicalize()?;
    if tmp.starts_with(state.canonicalize()?) {
        return Err(io::Error::other(
            "cannot check seats: the temporary folder is inside atm state",
        ));
    }
    Ok(tmp)
}

/// Service settings needed by the check-only command. None reach cargo, tests, or the version probe.
pub(crate) const CHECK_ENV: [&str; 8] = [
    "HOME",
    "ATM_CORE_HOME",
    "XDG_CONFIG_HOME",
    "ATM_CORE_BWRAP",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "PI_CODING_AGENT_DIR",
    "FREEHAND_HOME",
];

/// The systemd user unit the updater runs in. One name for every update, so systemd itself refuses a second
/// updater while one is running.
pub const UNIT: &str = "atm-update";

/// The systemd user unit of the daemon, which an update restarts.
pub const SERVICE: &str = "atmd.service";

/// A full commit id: forty lowercase hex digits. Never a branch, a tag or a short id, which can come to name
/// another commit after the owner said yes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit(String);

impl Commit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The first twelve digits of a commit id, for a line a person reads.
pub fn short(commit: &str) -> String {
    commit.chars().take(12).collect()
}

impl FromStr for Commit {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if text.len() == 40 && text.bytes().all(hex) {
            Ok(Self(text.to_owned()))
        } else {
            Err(
                "give the full commit id: forty lowercase hex digits, not a branch, a tag or a short id"
                    .to_owned(),
            )
        }
    }
}

impl fmt::Display for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where updates keep their files: `<state>/update`, readable and writable by the owner alone.
#[derive(Clone, Debug)]
pub struct Layout {
    state: PathBuf,
    dir: PathBuf,
}

impl Layout {
    pub fn new(state: &Path) -> Self {
        Self {
            state: state.to_path_buf(),
            dir: state.join("update"),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The socket of the daemon whose state folder this is.
    fn socket(&self) -> PathBuf {
        Paths::at(&self.state).socket()
    }

    /// Where the last update is, or how it ended.
    pub(crate) fn outcome(&self) -> PathBuf {
        self.dir.join("outcome.json")
    }

    /// The updater's own bare repository: main as fetched from the checkout.
    fn repo(&self) -> PathBuf {
        self.dir.join("repo.git")
    }

    /// The commit written out: what is checked and built.
    fn src(&self) -> PathBuf {
        self.dir.join("src")
    }

    /// The home folder the commit's code and git are given: the updater's own, and empty.
    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// Where a tmux that the commit's code starts without naming a socket puts it: never the owner's server.
    fn tmux(&self) -> PathBuf {
        self.dir.join("tmux")
    }

    /// The runtime folder the commit's code is given: no session bus and no socket of the owner's is in it.
    fn runtime(&self) -> PathBuf {
        self.dir.join("runtime")
    }

    /// Cargo's target folder, kept from one update to the next.
    fn target(&self) -> PathBuf {
        self.dir.join("target")
    }

    /// Where the build is installed before any live binary is touched.
    fn stage(&self) -> PathBuf {
        self.dir.join("stage")
    }

    /// Every folder of kept binaries.
    fn all_kept(&self) -> PathBuf {
        self.dir.join("kept")
    }

    /// Where the binaries that were live before `commit` are kept. One folder per run, so no later run
    /// overwrites what an earlier one kept.
    fn kept(&self, commit: &Commit) -> run::Step<PathBuf> {
        let now = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ");
        let dir = self.all_kept();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| e.to_string())?;
        tempfile::Builder::new()
            .prefix(&format!("{now}-before-{}-", short(commit.as_str())))
            .tempdir_in(dir)
            .map(tempfile::TempDir::keep)
            .map_err(|e| format!("cannot create kept folder: {e}"))
    }

    /// What the updater writes of its steps for `commit`. A second try of the same commit is added to it.
    pub fn log(&self, commit: &Commit) -> PathBuf {
        self.dir.join("logs").join(format!("{commit}.log"))
    }

    pub fn create(&self) -> io::Result<()> {
        let logs = self.dir.join("logs");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&logs)?;
        // A folder that was already there keeps the mode it had: make it the owner's alone again.
        for folder in [&self.dir, &logs] {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// Takes the one lock of all updates, held until the returned file is dropped. `Ok(None)`: it is held: by
    /// an updater, by something that only looks, or for an instant by a process that was being started while
    /// the lock was held here (it has a copy of the open file until it runs its own program). A caller that
    /// needs to tell these apart waits ([`Self::lock_within`]).
    pub fn try_lock(&self) -> io::Result<Option<File>> {
        self.try_lock_with(File::try_lock)
    }

    /// Inspect the update without mistaking another inspection for an updater.
    pub(crate) fn try_look_lock(&self) -> io::Result<Option<File>> {
        self.try_lock_with(File::try_lock_shared)
    }

    fn try_lock_with(
        &self,
        take: fn(&File) -> Result<(), TryLockError>,
    ) -> io::Result<Option<File>> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join("lock"))?;
        match take(&lock) {
            Ok(()) => Ok(Some(lock)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// [`Self::try_lock`], tried again for up to `within`: a holder that only looks lets go at once.
    pub fn lock_within(&self, within: Duration) -> io::Result<Option<File>> {
        self.lock_within_using(within, Self::try_lock)
    }

    pub(crate) fn look_within(&self, within: Duration) -> io::Result<Option<File>> {
        self.lock_within_using(within, Self::try_look_lock)
    }

    fn lock_within_using(
        &self,
        within: Duration,
        try_lock: fn(&Self) -> io::Result<Option<File>>,
    ) -> io::Result<Option<File>> {
        let deadline = Instant::now() + within;
        loop {
            match try_lock(self)? {
                Some(lock) => return Ok(Some(lock)),
                None if Instant::now() >= deadline => return Ok(None),
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

/// What one run of the updater is to do. It travels as the updater's arguments, each of which the daemon has
/// checked or taken from its own settings: only the commit and the names to tell come from the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub commit: Commit,
    /// The daemon's state folder.
    pub state: PathBuf,
    /// The checkout whose main the commit must be on, from the owner's settings.
    pub repo: PathBuf,
    /// Who is sent the outcome with its reason and log path. The owner is told by the daemon itself.
    pub notify: Vec<Address>,
}

impl Job {
    /// The updater's arguments after the binary, [`RUN_ARG`] first.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args = vec![
            OsString::from(RUN_ARG),
            OsString::from(self.commit.as_str()),
            self.state.clone().into_os_string(),
            self.repo.clone().into_os_string(),
        ];
        args.extend(self.notify.iter().map(|to| OsString::from(to.to_string())));
        args
    }

    /// Reads the arguments that follow [`RUN_ARG`].
    pub fn from_args(mut args: impl Iterator<Item = OsString>) -> Result<Self, String> {
        let usage = || format!("usage: atmd {RUN_ARG} COMMIT STATE REPO [NOTIFY]...");
        let text = |arg: OsString| arg.into_string().map_err(|_| usage());
        let folder = |arg: OsString| {
            let path = PathBuf::from(arg);
            if path.is_absolute() {
                Ok(path)
            } else {
                Err(usage())
            }
        };
        let commit = text(args.next().ok_or_else(usage)?)?.parse()?;
        let state = folder(args.next().ok_or_else(usage)?)?;
        let repo = folder(args.next().ok_or_else(usage)?)?;
        let notify = args
            .map(|arg| {
                let name = text(arg)?;
                name.parse::<Address>().map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            commit,
            state,
            repo,
            notify,
        })
    }
}

/// How an update stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The updater is at work, or died at the step the outcome names.
    Started,
    /// The commit is installed and the restarted daemon said it is that commit.
    Live,
    /// The new binaries were put in and did not come up; the kept ones were put back.
    RolledBack,
    /// The update stopped before any live binary was touched.
    NotInstalled,
}

impl State {
    pub fn words(self) -> &'static str {
        match self {
            State::Started => "started",
            State::Live => "live",
            State::RolledBack => "rolled back",
            State::NotInstalled => "not installed",
        }
    }
}

/// Bridge builds completed (whether or not the whole update went live), and channels left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOutcome {
    pub rebuilt: Vec<ValidId>,
    pub not_rebuilt: Vec<ValidId>,
}

impl ChannelOutcome {
    pub(crate) fn summary(&self) -> Option<String> {
        let names = |list: &[ValidId]| {
            list.iter()
                .map(ValidId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut parts = Vec::new();
        if !self.rebuilt.is_empty() {
            parts.push(format!("rebuilt: {}", names(&self.rebuilt)));
        }
        if !self.not_rebuilt.is_empty() {
            parts.push(format!("not rebuilt: {}", names(&self.not_rebuilt)));
        }
        (!parts.is_empty()).then(|| format!("Channels {}", parts.join("; ")))
    }
}

/// The staged daemon's check-only report. The updater can distinguish a refusal that blocks the
/// swap from one that only needs the owner's attention.
#[doc(hidden)]
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatPreflight {
    pub blocking: Vec<String>,
    pub warnings: Vec<String>,
}

/// Where the last update is or how it ended: `<state>/update/outcome.json`, written by the updater at every step
/// and read by the daemon, which tells the owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub commit: String,
    /// Stable for one attempt, including after the daemon marks the outcome told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub state: State,
    /// The step the updater reached last.
    pub step: String,
    /// The version of the commit, once it is written out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why the commit is not live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Saved seats that were refused but are not expected to run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seat_warnings: Vec<String>,
    /// The live binaries were being or have been replaced, and the old ones are not known to be back.
    pub swapped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<ChannelOutcome>,
    pub log: PathBuf,
    pub notify: Vec<Address>,
    /// The daemon has told the owner and those named.
    pub told: bool,
}

impl Outcome {
    /// What the daemon writes before it starts the updater's unit: the update is on its way, and whoever
    /// finds the lock free in the moment before the updater holds it knows not to take it for long.
    pub(crate) fn queued(job: &Job, log: PathBuf) -> io::Result<Self> {
        Ok(Self {
            run_id: Some(run_id()?),
            step: QUEUED.to_owned(),
            ..Self::started(job, log)
        })
    }

    /// Under the updater's lock, take over the ID assigned when the daemon queued this attempt.
    fn begin(job: &Job, layout: &Layout, log: PathBuf) -> io::Result<Self> {
        let queued = Self::load(layout)
            .ok()
            .flatten()
            .filter(|old| {
                old.commit == job.commit.as_str()
                    && old.state == State::Started
                    && old.step == QUEUED
                    && !old.told
            })
            .and_then(|old| old.run_id);
        Ok(Self {
            run_id: Some(queued.map_or_else(run_id, Ok)?),
            ..Self::started(job, log)
        })
    }

    fn started(job: &Job, log: PathBuf) -> Self {
        Self {
            commit: job.commit.to_string(),
            run_id: None,
            state: State::Started,
            step: "start".to_owned(),
            version: None,
            reason: None,
            seat_warnings: Vec::new(),
            swapped: false,
            channels: None,
            log,
            notify: job.notify.clone(),
            told: false,
        }
    }

    pub fn save(&self, layout: &Layout) -> io::Result<()> {
        fs_atomic::write_private(&layout.outcome(), &serde_json::to_vec_pretty(self)?)
    }

    /// Annotate a queued attempt under the lock without extending its waiting period.
    pub(crate) fn save_preserving_mtime(&self, layout: &Layout) -> io::Result<()> {
        let path = layout.outcome();
        let modified = fs::metadata(&path)?.modified()?;
        fs_atomic::write_private_at(&path, &serde_json::to_vec_pretty(self)?, modified)
    }

    /// The last update's outcome. `None`: there has been no update. A file that is no outcome is
    /// [`io::ErrorKind::InvalidData`], whatever is wrong with it.
    pub fn load(layout: &Layout) -> io::Result<Option<Self>> {
        match fs::read(layout.outcome()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Where an outcome file that cannot be read is moved to.
    pub fn aside(layout: &Layout) -> PathBuf {
        layout.dir.join("outcome.unreadable.json")
    }

    /// Moves an outcome file that cannot be read out of the way of the next update.
    pub fn set_aside(layout: &Layout) -> io::Result<()> {
        fs::rename(layout.outcome(), Self::aside(layout))
    }
}

fn run_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Waits until `deadline` for `child` to end. `None`: it had not, and it was killed together with its process
/// group, so with whatever it had started. The caller starts `child` as the leader of a group of its own.
pub(crate) fn ended_by(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            if let Ok(group) = libc::pid_t::try_from(child.id()) {
                // SAFETY: kill takes two integers. The child is not reaped yet, so its pid still names its group.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// How long a new updater waits for the lock. The daemon holds it when it looks at how the last update ended,
/// and for as long as a look at main takes, which has thirty seconds in all; another updater is not the
/// holder, since systemd runs one unit of the updater's name.
pub(crate) const LOCK_WITHIN: Duration = Duration::from_secs(60);

/// The step of an update whose unit the daemon has started and whose updater has not taken the lock yet.
pub(crate) const QUEUED: &str = "queued";

/// How long the steps before the swap may take in all: the copy, the download, the checks and the build. A step
/// that hangs would otherwise hold the lock, and so every later update, for good.
const PREPARE_WITHIN: Duration = Duration::from_secs(2 * 60 * 60);

/// How long systemd lets the updater's unit run: the time above, and far more than the swap, the restarts and
/// the health checks can take, each of which has a limit of its own. It ends an updater that hangs itself.
pub const UNIT_MAX_SECS: u64 = 3 * 60 * 60;

/// Runs the updater: the process the daemon started for one update. `Ok` only when the commit is live.
pub fn run(args: impl Iterator<Item = OsString>) -> Result<(), String> {
    let job = Job::from_args(args)?;
    let layout = Layout::new(&job.state);
    layout.create().map_err(|e| e.to_string())?;
    // Held to the end of the run. Nothing is written before it is held: the files are the holder's.
    let Some(_lock) = layout.lock_within(LOCK_WITHIN).map_err(|e| e.to_string())? else {
        return Err("another update is running".to_owned());
    };
    let mut log = run::Log::open(&layout.log(&job.commit)).map_err(|e| e.to_string())?;
    let mut outcome = Outcome::begin(&job, &layout, layout.log(&job.commit))
        .map_err(|error| error.to_string())?;
    match updater(&job, &layout, log) {
        Ok(mut updater) => {
            outcome = updater.run(outcome);
            log = updater.log;
        }
        Err((reason, unused)) => {
            outcome.state = State::NotInstalled;
            outcome.reason = Some(reason);
            log = unused;
        }
    }
    run::finish(&layout, &mut log, &outcome);
    match outcome.state {
        State::Live => Ok(()),
        state => Err(format!(
            "{} {}: {}",
            outcome.commit,
            state.words(),
            outcome.reason.as_deref().unwrap_or("no reason recorded")
        )),
    }
}

/// The updater for `job`, as this process finds itself: the binaries beside its own are the live ones. `Err`
/// gives the log back with the reason.
fn updater(job: &Job, layout: &Layout, log: run::Log) -> Result<run::Updater, (String, run::Log)> {
    let found = || {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let install = exe
            .parent()
            .ok_or("the updater's binary has no folder")?
            .to_path_buf();
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("the updater has no HOME")?);
        // Where the owner's cargo and rustup are: named in the updater's environment, or under his home.
        let under_home = |name: &str, default: &str| {
            std::env::var_os(name)
                .filter(|folder| !folder.is_empty())
                .map_or_else(|| home.join(default), PathBuf::from)
        };
        let homes = (
            under_home("CARGO_HOME", ".cargo"),
            under_home("RUSTUP_HOME", ".rustup"),
        );
        let path = std::env::var_os("PATH").ok_or("the updater has no PATH")?;
        let tools = run::Tools::find(&path)?;
        Ok::<_, String>((install, home, homes, path, tools))
    };
    match found() {
        Ok((install, host_home, (cargo_home, rustup_home), path, tools)) => Ok(run::Updater {
            job: job.clone(),
            paths: service_paths(&job.state),
            host_home,
            layout: layout.clone(),
            install,
            tools,
            cargo_home,
            rustup_home,
            path,
            health: run::Health {
                every: Duration::from_millis(500),
                within: Duration::from_secs(120),
                answer: run::ASK_WAIT,
            },
            prepare_within: PREPARE_WITHIN,
            systemctl_within: Duration::from_secs(120),
            log,
        }),
        Err(reason) => Err((reason, log)),
    }
}

/// The updater gets the service's config lookup context, while `state` is passed explicitly.
fn service_paths(state: &Path) -> Paths {
    let mut paths = Paths::resolve(
        std::env::var_os("ATM_CORE_HOME"),
        std::env::var_os("HOME"),
        std::env::var_os("XDG_CONFIG_HOME"),
    );
    paths.root = state.to_path_buf();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_queued_attempt_keeps_its_identity_through_completion_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let job = Job {
            commit: ID.parse().unwrap(),
            state: dir.path().join("state"),
            repo: dir.path().join("repo"),
            notify: Vec::new(),
        };
        let layout = Layout::new(&job.state);
        layout.create().unwrap();
        let log = layout.log(&job.commit);
        let queued = Outcome::queued(&job, log.clone()).unwrap();
        assert!(queued.run_id.is_some());
        queued.save(&layout).unwrap();
        let mut ended = Outcome::begin(&job, &layout, log.clone()).unwrap();
        assert_eq!(ended.run_id, queued.run_id);
        ended.state = State::Live;
        ended.save(&layout).unwrap();
        ended.told = true;
        ended.save(&layout).unwrap();
        assert_eq!(
            Outcome::load(&layout).unwrap().unwrap().run_id,
            queued.run_id
        );
        assert_ne!(Outcome::queued(&job, log).unwrap().run_id, queued.run_id);
    }

    #[test]
    fn only_a_full_lowercase_commit_id_is_a_commit() {
        assert_eq!(ID.parse::<Commit>().unwrap().as_str(), ID);
        let upper = ID.to_uppercase();
        let long = format!("{ID}0");
        for not in [
            "",
            "main",
            "HEAD",
            "origin/main",
            "0123456",
            "0123456789abcdef0123456789abcdef0123456",
            long.as_str(),
            upper.as_str(),
            "0123456789abcdef0123456789abcdef0123456g",
            " 123456789abcdef0123456789abcdef01234567",
            "-123456789abcdef0123456789abcdef01234567",
        ] {
            assert!(not.parse::<Commit>().is_err(), "{not:?}");
        }
    }

    #[test]
    fn an_update_folder_that_others_could_read_is_made_private_again() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        let mode = |folder: &Path| fs::metadata(folder).unwrap().permissions().mode() & 0o777;
        fs::create_dir_all(layout.dir().join("logs")).unwrap();
        for folder in [layout.dir().to_path_buf(), layout.dir().join("logs")] {
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        }
        layout.create().unwrap();
        assert_eq!(mode(layout.dir()), 0o700);
        assert_eq!(mode(&layout.dir().join("logs")), 0o700);
    }

    #[test]
    fn a_lock_that_is_held_is_waited_for_and_then_given_up_on() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        layout.create().unwrap();
        // Free: taken at once, however long the wait may be.
        let held = layout
            .lock_within(Duration::from_secs(3600))
            .unwrap()
            .unwrap();
        // Held for good: given up on when the wait is over.
        assert!(layout
            .lock_within(Duration::from_millis(60))
            .unwrap()
            .is_none());
        held.unlock().unwrap();
        drop(held);
        assert!(layout
            .lock_within(Duration::from_secs(3600))
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_job_reads_back_from_its_own_arguments() {
        let job = Job {
            commit: ID.parse().unwrap(),
            state: "/state/of atm".into(),
            repo: "/work/checkout".into(),
            notify: vec![Address::Agent("lead".into()), Address::Person("ada".into())],
        };
        let mut args = job.to_args().into_iter();
        assert_eq!(args.next().unwrap(), RUN_ARG);
        assert_eq!(Job::from_args(args).unwrap(), job);
    }

    #[test]
    fn a_job_is_refused_without_a_full_commit_or_with_relative_folders() {
        let read = |args: &[&str]| Job::from_args(args.iter().map(OsString::from));
        assert!(read(&[ID, "/state", "/repo"]).is_ok());
        assert!(read(&[]).is_err());
        assert!(read(&[ID, "/state"]).is_err());
        assert!(read(&["main", "/state", "/repo"]).is_err());
        assert!(read(&[ID, "state", "/repo"]).is_err());
        assert!(read(&[ID, "/state", "repo"]).is_err());
        assert!(read(&[ID, "/state", "/repo", "bad name"]).is_err());
    }

    #[test]
    fn the_lock_is_held_by_one_holder_at_a_time() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        layout.create().unwrap();
        let held = layout.try_lock().unwrap().unwrap();
        assert!(layout.try_lock().unwrap().is_none());
        // A concurrent fork may keep the file open, so unlock even if it copies the fd.
        held.unlock().unwrap();
        drop(held);
        assert!(layout.try_lock().unwrap().is_some());
    }
}

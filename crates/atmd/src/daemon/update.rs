//! The requests that update atm: `update.install` has this daemon install one commit of main,
//! `update.candidate` shows which commit that would be now, `update.status` says what is live and how the
//! last update ended, and `update.report` is the updater's word that it is done.
//!
//! Only the owner may ask any of them, and only in one of two ways ([`allowed`]): himself, or through a
//! channel that his settings mark for it (`update = true`), which is how a tap in `atm web` arrives. An agent
//! is refused before anything of its request is checked or acted on, whatever it may manage: what `atmd` runs
//! decides what every box is, so no grant reaches it. A restricted channel never arrives here: its table
//! in `channel.rs` names none of these. A channel with neither `scope` nor `people` acts as the owner
//! elsewhere; here it is refused unless it has the mark, so a chat bridge cannot install anything.
//!
//! What this daemon starts itself (a schedule's check command under `sandbox = none`, a usage probe and
//! whatever that runs) has the owner's login and no launcher above it, so everywhere else it is the owner. Here
//! it is refused: the owner did not type it. This holds for what stays below the daemon. A process that leaves
//! it, or an agent with no box that asks systemd itself to run something, is the owner's like any other.
//!
//! What the owner is shown before he says yes is read from the updater's own repository after a fetch of main
//! (`crate::update::mirror`): the commit's full id and its own subject, never text that came with a request.
//! A yes from a page carries `head`: it installs only what is still the head of main, so a page that has gone
//! stale installs nothing.
//!
//! The request names one commit by its full id and nothing else about the build: the checkout is the one in the
//! owner's settings, never one the caller picks. The work is done by the updater (`crate::update`), started in a
//! systemd user unit of its own so that restarting this daemon does not stop it.
//!
//! The daemon, not the updater, says how an update ended ([`tell`]): the updater asks it to when it is done, and
//! a daemon that starts looks for an outcome nobody was told. So the owner hears of an update whose updater
//! died, and of one that ended while no daemon was there to ask.

use super::who::Via;
use super::{internal, invalid_params, refused, route, Caller, Daemon};
use crate::update::mirror::{self, Mirror};
use crate::update::{
    ended_by, short, ChannelOutcome, Commit, Job, Layout, Outcome, State, CHECK_ENV, QUEUED,
    SERVICE, UNIT, UNIT_MAX_SECS,
};
use atm_core::address::Address;
use atm_core::message::Draft;
use atm_core::paths::Paths;
use atm_protocol::{
    code, UpdateCandidate, UpdateEnded, UpdateHead, UpdateInstallParams, UpdateRunning,
    UpdateStarted, UpdateStatus, WireError,
};
use serde::Deserialize;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use unicode_width::UnicodeWidthChar;

const STARTED_HERE: &str =
    "only the owner can update atm: this request comes from a command that atmd started itself";

/// How long systemd has to answer a question. One that hangs would otherwise hold the request, and with it the
/// claim that keeps a second update out.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// How long a look at main has in all: the fetch from the checkout, and the few questions after it. The lock
/// is held that long at most, which is less than a new updater waits for it.
const GIT_WITHIN: Duration = Duration::from_secs(30);

/// How long an update counts as on its way after the daemon started its unit, while no updater holds the lock.
/// The updater takes the lock first thing and gives up on it after [`crate::update::LOCK_WITHIN`]: one that
/// has not taken it by then is not coming.
const QUEUED_FOR: Duration = Duration::from_secs(90);

/// How long the daemon waits for the lock when something of its own only looks at it.
const LOCK_WITHIN: Duration = Duration::from_secs(2);

/// How long it waits before it takes a held lock for an updater's. The lock can read as held for an instant
/// after its holder let go: a process this daemon is starting at that moment holds a copy of every open file
/// until it has become the program it was started as.
const LOOK_WITHIN: Duration = Duration::from_millis(500);

/// The `[update]` table of the owner's settings.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    /// The checkout whose main is installed.
    repo: PathBuf,
    /// Who is sent the outcome of an update whose request names nobody.
    #[serde(default)]
    notify: Vec<String>,
}

/// Whether this caller may have atm updated, or be shown what an update would install. The owner, when he
/// asks himself or through a channel his settings mark for it. Everything else that has his login is refused:
/// what the daemon started, and every other channel.
fn allowed(caller: &Caller, via: &Via) -> Result<(), WireError> {
    let Caller::Person(_) = caller else {
        return Err(refused("only the owner can update atm"));
    };
    match via {
        Via::Owner | Via::Channel { update: true, .. } => Ok(()),
        Via::Daemon => Err(refused(STARTED_HERE)),
        Via::Channel { name, .. } => Err(refused(format!(
            "only the owner can update atm: channel '{name}' is not marked for it (update = true in its \
             [[channel]] table)"
        ))),
    }
}

pub(super) fn install(
    d: &Daemon,
    caller: &Caller,
    via: &Via,
    p: UpdateInstallParams,
) -> Result<UpdateStarted, WireError> {
    allowed(caller, via)?;
    let commit: Commit = p.commit.parse().map_err(invalid_params)?;
    let named = (p.notify.iter())
        .map(|name| told(name))
        .collect::<Result<Vec<_>, _>>()?;
    // One request at a time through the checks below; the updater's own lock covers the run.
    let _claim = d.claim("update").ok_or_else(running)?;
    let paths = &d.config().paths;
    let (repo, settled) = settings(paths)?;
    let notify = if named.is_empty() { settled } else { named };
    // Before anything is started: a daemon that is not the service must never restart the one that is.
    require_service()?;
    let state = fs::canonicalize(&paths.root).map_err(internal)?;
    let layout = Layout::new(&state);
    layout.create().map_err(internal)?;
    match layout.look_within(LOCK_WITHIN).map_err(internal)? {
        // An update whose updater is about to take the lock.
        Some(_lock) if on_its_way(&layout) => return Err(running()),
        // Released at the end of this arm: the updater takes it for the whole run.
        Some(_lock) if p.head => {
            let head = look(&layout, &repo, atm_core::build::commit()).map_err(internal)?;
            if let Some(why) = stale(&commit, &head, atm_core::build::commit()) {
                return Err(WireError::new(code::CONFLICT, why));
            }
        }
        Some(_lock) => (),
        None => return Err(running()),
    }
    // The new run writes over the last one's outcome: say first how that ended, if nobody was told.
    tell(d).map_err(internal)?;
    let log = layout.log(&commit);
    let job = Job {
        commit,
        state,
        repo,
        notify,
    };
    // Written before the unit is started: from here on a look at main does not take the lock from the
    // updater, and an updater that dies before it wrote anything has still left an update to tell of.
    let last = Outcome::load(&layout).ok().flatten();
    let queued = Outcome::queued(&job, log.clone()).map_err(internal)?;
    queued.save(&layout).map_err(internal)?;
    not_started(&layout, last, queued.run_id.as_deref(), start(&job))?;
    Ok(UpdateStarted {
        commit: job.commit.to_string(),
        unit: UNIT.to_owned(),
        log: log.display().to_string(),
    })
}

fn running() -> WireError {
    WireError::new(code::CONFLICT, "an update is already running")
}

/// After the mark of an update on its way was written and the unit was asked for: if the unit was not
/// started, nothing is on its way, and what the last update left (`last`) stands again. Without a definite
/// refusal, systemd may have started the unit: the mark stays, for the updater to write over or to grow old.
/// Restoring the old outcome then could overwrite what the updater has written by now.
fn not_started(
    layout: &Layout,
    last: Option<Outcome>,
    queued_id: Option<&str>,
    started: Result<(), WireError>,
) -> Result<(), WireError> {
    let Err(error) = started else {
        return Ok(());
    };
    if error.code == code::TIMEOUT {
        eprintln!("atmd: {}", error.message);
        if let Some(id) = queued_id {
            if let Err(error) = remember_start_problem(layout, id, &error.message) {
                eprintln!("atmd: cannot record the update start diagnostic: {error}");
            }
        }
    } else {
        let put_back = match last {
            Some(last) => last.save(layout),
            None => fs::remove_file(layout.outcome()),
        };
        if let Err(error) = put_back {
            eprintln!("atmd: cannot put back the last update's outcome: {error}");
        }
    }
    Err(error)
}

fn remember_start_problem(layout: &Layout, id: &str, reason: &str) -> io::Result<()> {
    // The updater may already be running or have written its own result. Annotate only our
    // queued mark, after excluding the updater and other outcome writers.
    let Some(_lock) = layout.lock_within(LOOK_WITHIN)? else {
        return Ok(());
    };
    if let Some(mut queued) = Outcome::load(layout)?.filter(|outcome| {
        outcome.run_id.as_deref() == Some(id)
            && outcome.state == State::Started
            && outcome.step == QUEUED
            && !outcome.told
    }) {
        queued.reason = Some(reason.to_owned());
        queued.save_preserving_mtime(layout)?;
    }
    Ok(())
}

/// Someone to send the outcome to: an agent or a person.
fn told(name: &str) -> Result<Address, WireError> {
    match name.parse::<Address>().map_err(invalid_params)? {
        Address::Group(_) => Err(invalid_params("--notify takes an agent or a person")),
        address @ (Address::Agent(_) | Address::Person(_)) => Ok(address),
        Address::Remote(_) => Err(invalid_params("--notify takes an agent or a person here")),
    }
}

/// The checkout named in the owner's settings, and whom they say to tell. Read at each request, so setting
/// them needs no restart.
fn settings(paths: &Paths) -> Result<(PathBuf, Vec<Address>), WireError> {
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
    let settings: Settings = update.try_into().map_err(|_| {
        invalid("invalid [update]: it takes repo = \"...\" and notify = [\"...\"],")
    })?;
    if !settings.repo.is_absolute() {
        return Err(invalid("[update].repo must be an absolute path"));
    }
    let notify = (settings.notify.iter())
        .map(|name| told(name))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("[update].notify takes agents and people,"))?;
    let repo = fs::canonicalize(&settings.repo)
        .ok()
        .filter(|repo| repo.is_dir())
        .ok_or_else(|| invalid("[update].repo is not a folder"))?;
    Ok((repo, notify))
}

/// `update.candidate`: what an update would install now, for the owner to look at before he says yes. The head
/// of main is fetched from his checkout into the updater's own repository and read there: nothing an agent
/// wrote anywhere else is shown.
pub(super) fn candidate(
    d: &Daemon,
    caller: &Caller,
    via: &Via,
) -> Result<UpdateCandidate, WireError> {
    allowed(caller, via)?;
    let busy = || WireError::new(code::CONFLICT, "atm is busy with another update request");
    let _claim = d.claim("update").ok_or_else(busy)?;
    let paths = &d.config().paths;
    let (repo, _) = settings(paths)?;
    let layout = Layout::new(&fs::canonicalize(&paths.root).map_err(internal)?);
    layout.create().map_err(internal)?;
    // An updater holds the lock exclusively. Looking may share the lock with status readers, but the claim
    // above still serializes every look that fetches into the mirror. Don't fetch if the updater is on its way.
    let lock = layout.look_within(LOCK_WITHIN).map_err(internal)?;
    let head = match &lock {
        Some(_) if !on_its_way(&layout) => {
            Some(look(&layout, &repo, atm_core::build::commit()).map_err(internal)?)
        }
        _ => None,
    };
    Ok(UpdateCandidate {
        status: observed_status(&layout),
        head,
    })
}

/// `update.status`: what is live, whether an updater is at work, and how the last update ended. Nothing is
/// fetched and nobody is told.
pub(super) fn status(d: &Daemon, caller: &Caller, via: &Via) -> Result<UpdateStatus, WireError> {
    allowed(caller, via)?;
    Ok(observed_status(&Layout::new(&d.config().paths.root)))
}

/// Whether the daemon has started an updater that has not taken the lock yet: the last outcome is the mark
/// the daemon wrote for it, that was not long ago, and nobody was told since that it never came.
fn on_its_way(layout: &Layout) -> bool {
    (Outcome::load(layout).ok().flatten()).is_some_and(|outcome| recently_queued(layout, &outcome))
}

fn recently_queued(layout: &Layout, outcome: &Outcome) -> bool {
    if outcome.state != State::Started || outcome.step != QUEUED || outcome.told {
        return false;
    }
    let written = fs::metadata(layout.outcome()).and_then(|file| file.modified());
    // A time in the future is a clock that was set back: nothing to wait for.
    written
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age < QUEUED_FOR)
}

/// Where an update that is still marked as started stopped, with no updater at work on it.
fn stopped_at(outcome: &Outcome) -> String {
    if outcome.step == QUEUED {
        format!("the updater did not start; its unit says why: journalctl --user -u {UNIT}")
    } else {
        format!("it stopped at step '{}'", outcome.step)
    }
}

fn observed_status(layout: &Layout) -> UpdateStatus {
    observe_with(layout, Layout::try_look_lock)
}

fn observe_with(
    layout: &Layout,
    probe: impl FnOnce(&Layout) -> io::Result<Option<fs::File>>,
) -> UpdateStatus {
    // An outcome that cannot be read is told of when the next update is asked for: here it is no outcome.
    let outcome = Outcome::load(layout).ok().flatten();
    let might_be_running = outcome
        .as_ref()
        .is_some_and(|outcome| outcome.state == State::Started && !outcome.told);
    // Completed outcomes and interruptions already reported are final without a lock. A shared probe
    // does not mistake another reader for an updater.
    let queued = |outcome: &Option<Outcome>| {
        outcome
            .as_ref()
            .is_some_and(|outcome| recently_queued(layout, outcome))
    };
    let (outcome, at_work) = if !might_be_running {
        (outcome, false)
    } else if queued(&outcome) {
        (outcome, true)
    } else {
        match probe(layout) {
            Ok(Some(_reader)) => {
                // The updater may have finished since the first read. Only the outcome read after
                // taking the lock can say it was interrupted rather than completed.
                let fresh = Outcome::load(layout).ok().flatten();
                let at_work = queued(&fresh);
                (fresh, at_work)
            }
            Ok(None) => (outcome, true),
            Err(_) => (outcome, false),
        }
    };
    let (running, last) = match outcome {
        Some(outcome) if at_work => (
            Some(UpdateRunning {
                commit: outcome.commit,
                step: outcome.step,
            }),
            None,
        ),
        Some(outcome) => {
            let (line, _) = words(&outcome, layout);
            let reason = match outcome.state {
                State::Started => {
                    let stopped = stopped_at(&outcome);
                    Some(match &outcome.reason {
                        Some(reason) => format!("{reason}; {stopped}"),
                        None => stopped,
                    })
                }
                _ => outcome.reason,
            };
            let written = fs::metadata(layout.outcome()).and_then(|file| file.modified());
            let at = written
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_millis() as u64);
            let ended = UpdateEnded {
                commit: outcome.commit,
                run_id: outcome.run_id,
                line,
                reason,
                log: outcome.log.display().to_string(),
                at,
            };
            (None, Some(ended))
        }
        None => (None, None),
    };
    UpdateStatus {
        version: atm_core::build::VERSION.to_owned(),
        commit: atm_core::build::commit().map(str::to_owned),
        running,
        last,
    }
}

/// The head of main in `checkout`, fetched into the updater's own repository and read there. `live`: the
/// commit this daemon was built from.
fn look(layout: &Layout, checkout: &Path, live: Option<&str>) -> Result<UpdateHead, String> {
    let path = std::env::var_os("PATH").ok_or("atmd has no PATH")?;
    let mirror = Mirror::find(&path, layout).ok_or("git is not on atmd's PATH")?;
    let until = Instant::now() + GIT_WITHIN;
    let run = |what: &str, mut git: Command| -> Result<String, String> {
        git.stdout(Stdio::piped()).stderr(Stdio::piped());
        let left = until.saturating_duration_since(Instant::now());
        let done = answer(git, left).map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => {
                format!(
                    "{what}: a look at main has {} s in all",
                    GIT_WITHIN.as_secs()
                )
            }
            _ => format!("{what}: {error}"),
        })?;
        if done.status.success() {
            Ok(String::from_utf8_lossy(&done.stdout).trim_end().to_owned())
        } else {
            let why = String::from_utf8_lossy(&done.stderr);
            let why = why.lines().next().unwrap_or("no reason given");
            Err(format!("{what} failed: {why}"))
        }
    };
    let read = |what: &str, args: &[&str]| {
        let mut git = mirror.git();
        git.args(args);
        run(what, git)
    };
    if let Some(init) = mirror.init() {
        run("git init", init)?;
    }
    // What a fetch that was killed left half-written goes: before this one, and after it if it fails.
    mirror.sweep();
    let fetched = run(
        "the fetch of main from the checkout",
        mirror.fetch(checkout),
    );
    if fetched.is_err() {
        mirror.sweep();
    }
    fetched?;
    let commit = read("git rev-parse", &["rev-parse", "--verify", mirror::MAIN])?;
    // A commit itself: a main that names a tag is fetched like any other, and is nothing to install.
    let no_commit = || "main of the checkout does not name a commit".to_owned();
    commit.parse::<Commit>().map_err(|_| no_commit())?;
    if read("git cat-file", &["cat-file", "-t", &commit])? != "commit" {
        return Err(no_commit());
    }
    let subject = clean(&read("git log", &["log", "-1", "--format=%s", &commit])?);
    // Only when the live commit is behind this one on main: otherwise the two are not in one line.
    let ahead = live
        .filter(|live| live.parse::<Commit>().is_ok())
        .filter(|live| read("", &["merge-base", "--is-ancestor", live, &commit]).is_ok())
        .and_then(|live| read("", &["rev-list", "--count", &format!("{live}..{commit}")]).ok())
        .and_then(|count| count.parse().ok());
    Ok(UpdateHead {
        commit,
        subject,
        ahead,
    })
}

/// A commit's subject as it is shown: one line of plain text of a bounded length. What is dropped is what
/// could make the line read as something else: control characters, the characters that are not seen
/// themselves ([`unseen`]), and all but two of the marks that sit on one character, so that no pile of them
/// reaches over the lines around.
fn clean(subject: &str) -> String {
    let mut marks = 0;
    (subject.chars())
        .filter(|&c| !c.is_control() && !unseen(c))
        .filter(|&c| {
            if c.width() == Some(0) {
                marks += 1;
                marks <= 2
            } else {
                marks = 0;
                true
            }
        })
        .take(200)
        .collect()
}

/// The format characters of Unicode and its line and paragraph separators: they turn the direction of the
/// text around them, join or split what is beside them, break the line, or carry hidden tags.
fn unseen(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Why `commit` is not what a look at main would offer now. `None`: it is the head of main, and not live.
fn stale(commit: &Commit, head: &UpdateHead, live: Option<&str>) -> Option<String> {
    if live == Some(commit.as_str()) {
        return Some(format!("{} is already live", short(commit.as_str())));
    }
    (head.commit != commit.as_str()).then(|| {
        format!(
            "main has moved to {} ({}): look again",
            head.commit, head.subject
        )
    })
}

/// This daemon is the main process of the daemon's systemd user unit. A daemon run by hand or by a test is not,
/// and an update started from it would restart the owner's real daemon with whatever it had built.
fn require_service() -> Result<(), WireError> {
    let mut ask = Command::new("systemctl");
    ask.args(["--user", "show", "--property=MainPID", "--value", SERVICE]);
    ask.stdout(Stdio::piped()).stderr(Stdio::null());
    let asked = answer(ask, ANSWER_WITHIN)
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

/// What `command` prints where the caller piped it, if it ends within `within`; it is killed if it does not.
/// For commands that print a line or two: more than a pipe holds would never be read.
fn answer(command: Command, within: Duration) -> io::Result<Output> {
    command_answer(command, within).map_err(AnswerError::into_io)
}

#[derive(Debug)]
enum AnswerError {
    Spawn(io::Error),
    Observe(io::Error),
}

impl AnswerError {
    fn into_io(self) -> io::Error {
        match self {
            Self::Spawn(error) | Self::Observe(error) => error,
        }
    }
}

fn command_answer(mut command: Command, within: Duration) -> Result<Output, AnswerError> {
    let mut child = command
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(AnswerError::Spawn)?;
    match ended_by(&mut child, Instant::now() + within).map_err(AnswerError::Observe)? {
        Some(_) => child.wait_with_output().map_err(AnswerError::Observe),
        None => Err(AnswerError::Observe(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no answer within {} s", within.as_secs()),
        ))),
    }
}

/// The version of systemd, as `systemd-run --version` prints it first: `systemd 257 (257.5)`.
fn systemd_version() -> Option<u32> {
    let mut ask = Command::new("systemd-run");
    ask.arg("--version");
    ask.stdout(Stdio::piped()).stderr(Stdio::null());
    let asked = answer(ask, ANSWER_WITHIN).ok()?;
    if !asked.status.success() {
        return None;
    }
    version_in(&String::from_utf8_lossy(&asked.stdout))
}

fn version_in(printed: &str) -> Option<u32> {
    let number = printed.lines().next()?.strip_prefix("systemd ")?;
    let digits = number
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(number.len());
    number.get(..digits)?.parse().ok()
}

/// The first systemd whose `systemd-run` replaces `$NAME` in the command only if not told otherwise. Older ones
/// always replace it.
const EXPANSION_SWITCH_SINCE: u32 = 254;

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
    // The updater limits its own steps; this ends one that hangs itself, so the lock is never held for good.
    command.arg(format!("--property=RuntimeMaxSec={UNIT_MAX_SECS}"));
    // A unit gets the user manager's environment, not this daemon's. The updater finds git and cargo where the
    // daemon finds its own tools, and sets what each of its steps sees itself.
    if let Some(path) = std::env::var_os("PATH").and_then(|path| path.into_string().ok()) {
        command.arg(format!("--setenv=PATH={path}"));
    }
    // Resolve the service's own settings during preflight, not settings supplied by the user manager.
    // Set absent variables to empty so user-manager defaults cannot silently change that context.
    for key in CHECK_ENV {
        let value = std::env::var_os(key).unwrap_or_default();
        let mut arg = std::ffi::OsString::from(format!("--setenv={key}="));
        if key == "ATM_CORE_HOME" && !value.is_empty() {
            arg.push(&job.state);
        } else {
            arg.push(value);
        }
        command.arg(arg);
    }
    let run: Vec<_> = std::iter::once(exe.into_os_string())
        .chain(job.to_args())
        .collect();
    // systemd-run replaces `$NAME` in the command it is given, and the paths in it are not ours to choose.
    match systemd_version() {
        Some(EXPANSION_SWITCH_SINCE..) => {
            command.arg("--expand-environment=no");
        }
        // No such switch before that version, and a systemd that does not say which it is may be either.
        _ if run.iter().any(|arg| arg.as_bytes().contains(&b'$')) => {
            return Err(refused(format!(
                "this systemd is older than {EXPANSION_SWITCH_SINCE} or does not say its version, and it \
                 would replace the '$' in a path of this update (atmd, the state folder or the checkout)"
            )));
        }
        _ => (),
    }
    command.arg("--").args(run);
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let ran = command_answer(command, ANSWER_WITHIN).map_err(unanswered)?;
    start_reply(ran)
}

fn start_reply(ran: Output) -> Result<(), WireError> {
    if ran.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&ran.stderr);
    let why = stderr
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    // A signal or unrecognized error may be after the unit was submitted. In particular, losing the
    // bus reply to StartTransientUnit says nothing about whether systemd received and acted on it.
    if let Some((why, kind)) = why
        .filter(|_| ran.status.code().is_some())
        .and_then(|why| known_start_rejection(why).map(|kind| (why, kind)))
    {
        return Err(WireError::new(
            kind,
            format!("cannot start the updater: {why}"),
        ));
    }
    Err(start_uncertain(
        why.map_or_else(|| ran.status.to_string(), str::to_owned),
    ))
}

fn known_start_rejection(why: &str) -> Option<&'static str> {
    if [
        "Failed to connect to bus:",
        "Failed to connect to user scope bus ",
        "Failed to connect to system scope bus ",
    ]
    .into_iter()
    .any(|prefix| why.starts_with(prefix))
    {
        return Some(code::INTERNAL);
    }
    let reason = why.strip_prefix("Failed to start transient service unit: ")?;
    if reason
        .strip_prefix(&format!("Unit {UNIT}.service "))
        .is_some_and(|detail| {
            detail == "was already loaded or has a fragment file." || detail == "already exists."
        })
    {
        Some(code::CONFLICT)
    } else if matches!(
        reason,
        "Access denied" | "Interactive authentication required."
    ) {
        Some(code::INTERNAL)
    } else {
        None
    }
}

fn unanswered(error: AnswerError) -> WireError {
    match error {
        AnswerError::Spawn(error) => internal(format!("cannot run systemd-run: {error}")),
        AnswerError::Observe(error) => start_uncertain(error),
    }
}

fn start_uncertain(why: impl std::fmt::Display) -> WireError {
    WireError::new(
        code::TIMEOUT,
        format!("systemd-run: {why}; the updater may have started all the same, the status says"),
    )
}

/// `update.report`: the updater has ended and asks the daemon to say so.
pub(super) fn report(d: &Daemon, caller: &Caller, via: &Via) -> Result<(), WireError> {
    allowed(caller, via)?;
    tell(d).map_err(internal)
}

/// Says how the last update ended, once: one plain line to the owner, and the reason and the log to those the
/// request named. Nothing while an updater is still at work, and nothing a second time.
pub(super) fn tell(d: &Daemon) -> io::Result<()> {
    // One teller at a time: a report and a new request can meet here.
    let Some(_claim) = d.claim("update.tell") else {
        return Ok(());
    };
    let layout = Layout::new(&d.config().paths.root);
    let owner = crate::procid::own_login()
        .map(Address::Person)
        .ok_or_else(|| io::Error::other("the owner has no login name"))?;
    tell_through(&layout, &owner, |draft| {
        route::tell(d, draft)
            .map(drop)
            .map_err(|error| io::Error::other(error.message))
    })
}

/// [`tell`], with `say` storing and handing on each notice.
fn tell_through(
    layout: &Layout,
    owner: &Address,
    mut say: impl FnMut(Draft) -> io::Result<()>,
) -> io::Result<()> {
    let notice = |from: &Address, to: &Address, body: String| Draft {
        firing: None,
        from: from.clone(),
        to: to.clone(),
        body,
        reply_to: None,
        blocker: false,
        fyi: false,
        notice: true,
        final_text: false,
        sent_at: None,
    };
    let mut outcome = match Outcome::load(layout) {
        Ok(Some(outcome)) => outcome,
        Ok(None) => return Ok(()),
        // A file that is no outcome says nothing of the last update, and must not stand in the way of the next
        // one for good: the owner is told, and it is moved aside. An updater at work writes a new one.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
            if let Some(_lock) = layout.lock_within(LOOK_WITHIN)? {
                // Told first: if the line cannot be stored the file stays, and the next ask tells again.
                let aside = Outcome::aside(layout);
                say(notice(
                    owner,
                    owner,
                    format!(
                        "how the last atm update ended cannot be read ({error}); what it left is kept as {}",
                        aside.display()
                    ),
                ))?;
                Outcome::set_aside(layout)?;
            }
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if outcome.told {
        return Ok(());
    }
    // Held while telling, so no updater starts and writes over what is being told.
    let _lock = match outcome.state {
        // Still marked as started: an updater on its way or at work, which holds the lock for all of its run
        // and will ask when it is done, or one that died. A holder that only looked is waited out.
        State::Started if on_its_way(layout) => return Ok(()),
        State::Started => match layout.lock_within(LOOK_WITHIN)? {
            None => return Ok(()),
            lock => lock,
        },
        // The updater that asks at its end still holds it.
        _ => layout.try_lock()?,
    };
    let (line, details) = words(&outcome, layout);
    // In the name of the first agent told, as a stop notice is in its agent's: the line then stands in the
    // conversation the owner said yes in. With no agent named, it is the owner's own note.
    let speaker = (outcome.notify.iter())
        .find(|to| matches!(to, Address::Agent(_)))
        .unwrap_or(owner);
    // The owner's line first. If it cannot be posted, nothing is marked as told: the next ask tries again.
    say(notice(speaker, owner, line))?;
    for to in &outcome.notify {
        // One that cannot be told (an agent that is not running) does not keep the others from hearing.
        if let Err(error) = say(notice(owner, to, details.clone())) {
            eprintln!("atmd: cannot tell {to} of the update: {error}");
        }
    }
    outcome.told = true;
    outcome.save(layout)
}

/// The owner's one line, and what those named are sent.
fn words(outcome: &Outcome, layout: &Layout) -> (String, String) {
    // An outcome still marked as started, with no updater at work: it died at the step it names.
    let state = match outcome.state {
        State::Started => "update interrupted",
        state => state.words(),
    };
    let id = short(&outcome.commit);
    let mut line = match &outcome.version {
        Some(version) => format!("atm {version} ({id}) {state}"),
        None => format!("atm ({id}) {state}"),
    };
    let mut details = format!("atm update to {}: {state}", outcome.commit);
    if outcome.state == State::Started && outcome.step == QUEUED {
        details.push_str(&format!("\n{}", stopped_at(outcome)));
    } else if outcome.state == State::Started {
        details.push_str(&format!(" at step '{}'", outcome.step));
    }
    if let Some(reason) = &outcome.reason {
        details.push_str(&format!("\n{reason}"));
    }
    if !outcome.seat_warnings.is_empty() {
        // A count only: the names can run to dozens and go in the details, or the line fills a phone screen.
        let count = outcome.seat_warnings.len();
        let plural = if count == 1 { "" } else { "s" };
        line.push_str(&format!("; {count} stopped seat warning{plural}"));
        details.push_str(&format!(
            "\nStopped seat warnings:\n{}",
            outcome.seat_warnings.join("\n")
        ));
    }
    if outcome.swapped && outcome.state != State::Live {
        details.push_str(&format!(
            "\nThe installed binaries may be the new ones. The ones that were live are kept under {}",
            layout.dir().join("kept").display()
        ));
    }
    details.push_str(&format!("\nlog: {}", outcome.log.display()));
    if let Some(summary) = outcome.channels.as_ref().and_then(ChannelOutcome::summary) {
        line.push_str(&format!("; {summary}"));
        details.push_str(&format!("\n{summary}"));
    } else if outcome.channels.is_none() {
        details.push_str("\nChannel bridges such as atm-wa were not updated.");
    }
    (line, details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn outcome(state: State) -> Outcome {
        Outcome {
            commit: ID.to_owned(),
            run_id: None,
            state,
            step: "health".to_owned(),
            version: Some("1.2.3".to_owned()),
            reason: None,
            seat_warnings: Vec::new(),
            swapped: false,
            channels: None,
            log: "/state/update/logs/x.log".into(),
            notify: Vec::new(),
            told: false,
        }
    }

    #[test]
    fn an_outcome_the_owner_could_not_be_told_is_told_at_the_next_ask() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        layout.create().unwrap();
        let mut ended = outcome(State::Live);
        ended.notify = vec![Address::Agent("lead".to_owned())];
        ended.save(&layout).unwrap();
        let owner = Address::Person("ada".to_owned());

        // The store refuses the owner's line: nobody is told anything, and the outcome is not marked.
        let mut tried = Vec::new();
        let failed = tell_through(&layout, &owner, |draft| {
            tried.push(draft.to);
            Err(io::Error::other("the disk is full"))
        });
        assert_eq!(failed.unwrap_err().to_string(), "the disk is full");
        assert_eq!(tried, std::slice::from_ref(&owner));
        assert!(!Outcome::load(&layout).unwrap().unwrap().told);

        // Asked again, the line is stored. A copy that cannot be delivered does not undo that.
        let mut said = Vec::new();
        tell_through(&layout, &owner, |draft| {
            let copy = draft.to != owner;
            said.push((draft.from, draft.to, draft.body));
            if copy {
                Err(io::Error::other("lead is not running"))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(said.len(), 2, "{said:?}");
        let lead = Address::Agent("lead".to_owned());
        assert_eq!(
            said.first().unwrap(),
            &(
                lead.clone(),
                owner.clone(),
                "atm 1.2.3 (0123456789ab) live".to_owned()
            )
        );
        assert_eq!(
            said.get(1).map(|(from, to, _)| (from, to)),
            Some((&owner, &lead))
        );
        assert!(Outcome::load(&layout).unwrap().unwrap().told);
        // And nothing a third time.
        tell_through(&layout, &owner, |_| panic!("told twice")).unwrap();
    }

    #[test]
    fn an_outcome_that_cannot_be_read_stays_until_the_owner_was_told() {
        let state = tempfile::tempdir().unwrap();
        let layout = Layout::new(state.path());
        layout.create().unwrap();
        let file = layout.dir().join("outcome.json");
        fs::write(&file, "not an outcome").unwrap();
        let owner = Address::Person("ada".to_owned());

        let failed = tell_through(&layout, &owner, |_| {
            Err(io::Error::other("the disk is full"))
        });
        assert_eq!(failed.unwrap_err().to_string(), "the disk is full");
        assert_eq!(fs::read_to_string(&file).unwrap(), "not an outcome");
        assert!(!Outcome::aside(&layout).exists());

        let mut said = Vec::new();
        tell_through(&layout, &owner, |draft| {
            said.push(draft.body);
            Ok(())
        })
        .unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(!file.exists());
        assert_eq!(
            fs::read_to_string(Outcome::aside(&layout)).unwrap(),
            "not an outcome"
        );
    }

    /// A checkout with two commits on main, and its two ids, oldest first.
    fn checkout(dir: &Path) -> (PathBuf, [String; 2]) {
        let checkout = dir.join("check out");
        fs::create_dir(&checkout).unwrap();
        let ids = [commit(&checkout, "one"), commit(&checkout, "two: the head")];
        (checkout, ids)
    }

    fn git(checkout: &Path, args: &[&str]) -> String {
        let done = Command::new("git")
            .current_dir(checkout)
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    /// One more commit on main with this subject; its id.
    fn commit(checkout: &Path, subject: &str) -> String {
        if !checkout.join(".git").exists() {
            git(checkout, &["init", "--quiet", "--initial-branch=main"]);
        }
        fs::write(checkout.join("file"), subject).unwrap();
        git(checkout, &["add", "."]);
        git(checkout, &["commit", "--quiet", "-m", subject]);
        git(checkout, &["rev-parse", "HEAD"])
    }

    fn private_layout(dir: &Path) -> Layout {
        let layout = Layout::new(&dir.join("state"));
        layout.create().unwrap();
        layout
    }

    #[test]
    fn a_look_names_the_head_of_main_as_the_updaters_own_repository_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let (checkout, [first, second]) = checkout(dir.path());
        let head = |live: Option<&str>| look(&layout, &checkout, live).unwrap();
        // With the live commit one behind on main, the same, unknown, and not said.
        let seen = head(Some(&first));
        assert_eq!(
            seen,
            UpdateHead {
                commit: second.clone(),
                subject: "two: the head".to_owned(),
                ahead: Some(1),
            }
        );
        assert_eq!(head(Some(&second)).ahead, Some(0));
        assert_eq!(head(Some(ID)).ahead, None);
        assert_eq!(head(Some("main")).ahead, None);
        assert_eq!(head(None).ahead, None);

        // What the checkout's folder shows is not what is read: another branch is checked out there, with a
        // file changed and not committed. Main is still what it was.
        git(&checkout, &["checkout", "--quiet", "-b", "side"]);
        let side = commit(&checkout, "on a side branch");
        fs::write(checkout.join("file"), "not committed").unwrap();
        assert_eq!(head(None).commit, second);
        // A live commit that main does not hold cannot be compared.
        assert_eq!(head(Some(&side)).ahead, None);

        // Main moves on: the next look says so, and the first commit is now two behind.
        git(&checkout, &["checkout", "--quiet", "--force", "main"]);
        let third = commit(&checkout, "three");
        let seen = head(Some(&first));
        assert_eq!((seen.commit, seen.ahead), (third.clone(), Some(2)));
        // Main is moved back: the head is the older commit again, and the newer one is not behind it.
        git(&checkout, &["reset", "--quiet", "--hard", &second]);
        let seen = head(Some(&third));
        assert_eq!((seen.commit, seen.ahead), (second.clone(), None));

        // A main that names a tag of a commit is nothing to install.
        git(
            &checkout,
            &["tag", "-a", "release", "-m", "release", &second],
        );
        let tag = git(&checkout, &["rev-parse", "release"]);
        fs::write(checkout.join(".git/refs/heads/main"), format!("{tag}\n")).unwrap();
        assert_eq!(
            look(&layout, &checkout, None).unwrap_err(),
            "main of the checkout does not name a commit"
        );
        // A fetch that was killed can leave the locks it held on main and on the packed names behind: they
        // do not keep the next look from main.
        git(&checkout, &["reset", "--quiet", "--hard", &third]);
        for lock in ["refs/update/main.lock", "packed-refs.lock"] {
            fs::write(layout.dir().join("repo.git").join(lock), "").unwrap();
        }
        assert_eq!(look(&layout, &checkout, None).unwrap().commit, third);
        // A checkout that is none says so in git's words.
        let none = look(&layout, dir.path(), None).unwrap_err();
        assert!(
            none.starts_with("the fetch of main from the checkout failed: "),
            "{none}"
        );
    }

    /// git runs its serving side in the checkout, which agents can write. Nothing they can set there, and
    /// nothing a built commit's code can leave in the updater's home, names a command that the fetch runs.
    #[test]
    fn settings_in_the_checkout_or_in_the_updaters_home_run_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let (checkout, [_, second]) = checkout(dir.path());
        let ran = dir.path().join("ran");
        let hook = dir.path().join("hook.sh");
        fs::write(
            &hook,
            format!("#!/bin/sh\necho ran >> '{}'\nexec \"$@\"\n", ran.display()),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let hook = hook.display().to_string();
        for key in [
            "uploadpack.packObjectsHook",
            "core.fsmonitor",
            "core.alternateRefsCommand",
            "core.sshCommand",
            "core.pager",
            "credential.helper",
        ] {
            git(&checkout, &["config", key, &hook]);
        }
        // The same setting where git does heed it for any user: in the home this git is given.
        let home = layout.dir().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(".gitconfig"),
            format!("[uploadpack]\n\tpackObjectsHook = {hook}\n"),
        )
        .unwrap();
        assert_eq!(look(&layout, &checkout, None).unwrap().commit, second);
        assert!(!ran.exists(), "{}", fs::read_to_string(&ran).unwrap());
    }

    #[test]
    fn a_subject_is_shown_as_one_plain_bounded_line() {
        assert_eq!(
            clean("fix(atmd): say it plainly"),
            "fix(atmd): say it plainly"
        );
        assert_eq!(clean("a\u{1b}[31mred\u{7}\tb"), "a[31mredb");
        // Text that would turn the line around is dropped: what follows reads as it is written.
        assert_eq!(clean("safe \u{202e}evil\u{2066} end"), "safe evil end");
        let long = "x".repeat(500);
        assert_eq!(clean(&long).chars().count(), 200);
        assert_eq!(clean("größer als ü"), "größer als ü");
        // What is not seen itself goes: a break of the line or the paragraph, what joins or has no width,
        // a soft hyphen, hidden tags.
        assert_eq!(clean("one\u{2028}two\u{2029}three"), "onetwothree");
        assert_eq!(
            clean("a\u{200b}b\u{200d}c\u{feff}d\u{ad}e\u{2060}f"),
            "abcdef"
        );
        assert_eq!(clean("ok\u{e0001}\u{e0069}\u{e007f}"), "ok");
        // A pile of marks on one character is cut to two, in any script; an accent stays.
        assert_eq!(
            clean("Z\u{300}\u{301}\u{302}\u{303}a\u{e49}\u{e49}\u{e49}!"),
            "Z\u{300}\u{301}a\u{e49}\u{e49}!"
        );
        assert_eq!(clean("e\u{301}tude"), "e\u{301}tude");
    }

    /// A unit that was not started leaves no update on its way; a systemd that gave no answer may have
    /// started it, and what its updater may have written by now is not written over.
    #[test]
    fn only_a_start_that_clearly_failed_puts_the_last_outcome_back() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let mut queued = outcome(State::Started);
        queued.step = QUEUED.to_owned();
        queued.run_id = Some("this-attempt".to_owned());
        let id = queued.run_id.as_deref();
        let mut last = outcome(State::RolledBack);
        last.told = true;
        let loaded = || Outcome::load(&layout).unwrap();

        let gave_none = unanswered(AnswerError::Observe(io::Error::new(
            io::ErrorKind::TimedOut,
            "no answer within 10 s",
        )));
        assert_eq!(gave_none.code, code::TIMEOUT);
        assert_eq!(
            gave_none.message,
            "systemd-run: no answer within 10 s; the updater may have started all the same, the status says"
        );
        let missing = unanswered(AnswerError::Spawn(io::Error::new(
            io::ErrorKind::NotFound,
            "no such file",
        )));
        assert_eq!(missing.code, code::INTERNAL);
        assert_eq!(missing.message, "cannot run systemd-run: no such file");

        queued.save(&layout).unwrap();
        let path = layout.outcome();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - QUEUED_FOR)
            .unwrap();
        let written = || fs::metadata(&path).unwrap().modified().unwrap();
        let queued_at = written();
        assert!(not_started(&layout, Some(last.clone()), id, Ok(())).is_ok());
        assert_eq!(loaded(), Some(queued.clone()));
        let said = not_started(&layout, Some(last.clone()), id, Err(gave_none)).unwrap_err();
        assert_eq!(said.code, code::TIMEOUT);
        let mut annotated = queued.clone();
        annotated.reason = Some(said.message);
        assert_eq!(
            loaded(),
            Some(annotated),
            "the mark stays with its diagnostic"
        );
        assert_eq!(written(), queued_at, "the queue window did not restart");
        // An I/O failure after spawn does not rule out an updater or let us overwrite its result.
        let mut live = outcome(State::Live);
        live.run_id = queued.run_id.clone();
        live.save(&layout).unwrap();
        let unreadable = unanswered(AnswerError::Observe(io::Error::other("cannot read stderr")));
        let said =
            not_started(&layout, Some(last.clone()), id, Err(unreadable.clone())).unwrap_err();
        assert_eq!(said.code, code::TIMEOUT);
        assert!(said.message.contains("cannot read stderr"));
        assert_eq!(loaded(), Some(live));
        queued.save(&layout).unwrap();
        not_started(
            &layout,
            Some(last.clone()),
            Some("different-attempt"),
            Err(unreadable),
        )
        .unwrap_err();
        assert_eq!(loaded(), Some(queued.clone()));
        let said = not_started(&layout, Some(last.clone()), id, Err(missing)).unwrap_err();
        assert_eq!(said.code, code::INTERNAL);
        assert_eq!(loaded(), Some(last));
        // With no update before it, the mark just goes.
        queued.save(&layout).unwrap();
        not_started(&layout, None, id, Err(running())).unwrap_err();
        assert_eq!(loaded(), None);
    }

    /// Between the daemon starting the unit and the updater taking the lock, the update is at work all the
    /// same; one whose updater never took it has died, and is told as such.
    #[test]
    fn an_update_on_its_way_is_at_work_until_its_updater_should_have_come() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let mut queued = outcome(State::Started);
        queued.step = QUEUED.to_owned();
        queued.version = None;
        queued.save(&layout).unwrap();
        let owner = Address::Person("ada".to_owned());
        let told = || {
            let mut said = Vec::new();
            tell_through(&layout, &owner, |draft| {
                said.push(draft.body);
                Ok(())
            })
            .unwrap();
            said
        };
        let at = |time: SystemTime| {
            let file = fs::File::options()
                .write(true)
                .open(layout.outcome())
                .unwrap();
            file.set_modified(time).unwrap();
        };
        // Nobody holds the lock, and it is at work: nothing is said of it.
        assert!(on_its_way(&layout));
        assert_eq!(
            observed_status(&layout).running,
            Some(UpdateRunning {
                commit: ID.to_owned(),
                step: "queued".to_owned()
            })
        );
        assert_eq!(told(), [""; 0]);
        // A clock that was set back makes the mark one of the future: nothing to wait for.
        at(SystemTime::now() + Duration::from_secs(3600));
        assert!(!on_its_way(&layout));
        // Longer ago than an updater waits for the lock: it is not coming.
        assert!(QUEUED_FOR > crate::update::LOCK_WITHIN);
        at(SystemTime::now() - QUEUED_FOR);
        assert!(!on_its_way(&layout));
        let died = observed_status(&layout);
        assert_eq!(died.running, None);
        let last = died.last.unwrap();
        assert_eq!(last.line, "atm (0123456789ab) update interrupted");
        let why = "the updater did not start; its unit says why: journalctl --user -u atm-update";
        assert_eq!(last.reason.as_deref(), Some(why));
        assert!(words(&queued, &layout).1.contains(&format!("\n{why}\n")));
        assert_eq!(told(), ["atm (0123456789ab) update interrupted"]);
        // Telling wrote the file again: it is not on its way for that.
        assert!(!on_its_way(&layout));
        assert_eq!(observed_status(&layout).running, None);

        // An updater's own step with nobody at the lock is one that died, however new.
        outcome(State::Started).save(&layout).unwrap();
        assert!(!on_its_way(&layout));
    }

    #[test]
    fn a_tap_installs_only_the_head_of_main_that_is_not_live() {
        let commit: Commit = ID.parse().unwrap();
        let other = "89abcdef0123456789abcdef0123456789abcdef";
        let head = |id: &str| UpdateHead {
            commit: id.to_owned(),
            subject: "the subject".to_owned(),
            ahead: None,
        };
        assert_eq!(stale(&commit, &head(ID), None), None);
        assert_eq!(stale(&commit, &head(ID), Some(other)), None);
        assert_eq!(
            stale(&commit, &head(other), None).unwrap(),
            format!("main has moved to {other} (the subject): look again")
        );
        assert_eq!(
            stale(&commit, &head(ID), Some(ID)).unwrap(),
            "0123456789ab is already live"
        );
    }

    #[test]
    fn only_the_owner_himself_or_a_channel_marked_for_it_may_update() {
        let owner = Caller::Person("ada".parse().unwrap());
        let channel = |update| Via::Channel {
            name: "relay".parse().unwrap(),
            update,
        };
        assert!(allowed(&owner, &Via::Owner).is_ok());
        assert!(allowed(&owner, &channel(true)).is_ok());
        let refusal = |via: &Via| {
            let error = allowed(&owner, via).unwrap_err();
            assert_eq!(error.code, code::REFUSED);
            error.message
        };
        assert_eq!(refusal(&Via::Daemon), STARTED_HERE);
        assert_eq!(
            refusal(&channel(false)),
            "only the owner can update atm: channel 'relay' is not marked for it (update = true in its \
             [[channel]] table)"
        );
    }

    #[test]
    fn an_interrupted_update_does_not_look_running_while_a_looker_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        outcome(State::Started).save(&layout).unwrap();
        let _looker = layout.try_look_lock().unwrap().unwrap();
        let status = observed_status(&layout);
        assert_eq!(status.running, None);
        assert_eq!(
            status.last.unwrap().line,
            "atm 1.2.3 (0123456789ab) update interrupted"
        );
    }

    #[test]
    fn a_failed_start_needs_an_exit_code_and_a_definite_rejection() {
        use std::os::unix::process::ExitStatusExt;

        let reported = |raw, stderr: &str| {
            start_reply(Output {
                status: std::process::ExitStatus::from_raw(raw),
                stdout: Vec::new(),
                stderr: stderr.as_bytes().to_vec(),
            })
        };
        let bus_error = "Failed to connect to user scope bus via local transport: No medium found";
        assert!(reported(0, "").is_ok());
        assert_eq!(
            reported(1 << 8, bus_error).unwrap_err().code,
            code::INTERNAL
        );
        assert_eq!(
            reported(
                1 << 8,
                "Failed to start transient service unit: Unit atm-update.service was already loaded or has a fragment file."
            ).unwrap_err().code,
            code::CONFLICT
        );
        for (raw, stderr) in [
            (libc::SIGKILL, bus_error),
            (1 << 8, ""),
            (1 << 8, "Failed to wait for job"),
            (
                1 << 8,
                "Failed to start transient service unit: Connection timed out",
            ),
        ] {
            let error = reported(raw, stderr).unwrap_err();
            assert_eq!(error.code, code::TIMEOUT, "{}", error.message);
        }
    }

    #[test]
    fn status_reads_the_result_if_the_updater_finishes_before_the_probe() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let writer = layout.try_lock().unwrap().unwrap();
        outcome(State::Started).save(&layout).unwrap();
        let status = observe_with(&layout, |layout| {
            let mut live = outcome(State::Live);
            live.told = true;
            live.save(layout).unwrap();
            // A concurrent fork in another test can briefly keep a copy of the lock fd.
            writer.unlock().unwrap();
            layout.try_look_lock()
        });
        assert!(status.running.is_none());
        assert_eq!(status.last.unwrap().line, "atm 1.2.3 (0123456789ab) live");
    }

    #[test]
    fn reading_a_completed_outcome_does_not_create_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        outcome(State::Live).save(&layout).unwrap();
        assert!(observed_status(&layout).last.is_some());
        assert!(!layout.dir().join("lock").exists());
    }

    #[test]
    fn the_state_says_what_runs_and_how_the_last_update_ended() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        // No update yet.
        let none = observed_status(&layout);
        assert_eq!((none.running, none.last), (None, None));
        assert_eq!(none.version, atm_core::build::VERSION);

        // An updater is at work.
        outcome(State::Started).save(&layout).unwrap();
        let writer = layout.try_lock().unwrap().unwrap();
        let at_work = observed_status(&layout);
        assert_eq!(
            at_work.running,
            Some(UpdateRunning {
                commit: ID.to_owned(),
                step: "health".to_owned()
            })
        );
        assert_eq!(at_work.last, None);
        // The same outcome with no updater: it died there. A fork may still have the fd.
        writer.unlock().unwrap();
        drop(writer);
        let died = observed_status(&layout);
        assert_eq!(died.running, None);
        let last = died.last.unwrap();
        assert_eq!(last.line, "atm 1.2.3 (0123456789ab) update interrupted");
        assert_eq!(last.reason.as_deref(), Some("it stopped at step 'health'"));

        // One that ended, also while the lock is held by something that only looks.
        let mut failed = outcome(State::RolledBack);
        failed.reason = Some("it did not come up".to_owned());
        failed.save(&layout).unwrap();
        let written = fs::metadata(layout.outcome()).unwrap().modified().unwrap();
        let at = written.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(at > 0);
        for _looker in [None, layout.try_look_lock().unwrap()] {
            let ended = observed_status(&layout);
            assert_eq!(ended.running, None);
            assert_eq!(
                ended.last,
                Some(UpdateEnded {
                    commit: ID.to_owned(),
                    run_id: None,
                    line: "atm 1.2.3 (0123456789ab) rolled back".to_owned(),
                    reason: Some("it did not come up".to_owned()),
                    log: "/state/update/logs/x.log".to_owned(),
                    at,
                })
            );
        }
        // An outcome that cannot be read is none here.
        fs::write(layout.dir().join("outcome.json"), "{").unwrap();
        assert_eq!(observed_status(&layout).last, None);
    }

    #[test]
    fn systemd_says_its_version_first() {
        assert_eq!(
            version_in("systemd 257 (257.5-1-arch)\n+PAM +AUDIT\n"),
            Some(257)
        );
        assert_eq!(version_in("systemd 253\n"), Some(253));
        assert_eq!(version_in("systemd 256~rc3 (256~rc3)\n"), Some(256));
        for other in [
            "",
            "systemd\n",
            "systemd  257\n",
            "systemd v257\n",
            "run 257\n",
        ] {
            assert_eq!(version_in(other), None, "{other:?}");
        }
    }

    #[test]
    fn a_command_that_does_not_answer_is_killed() {
        // It would run for an hour: the answer is that it did not end, long before that.
        let mut hangs = Command::new("sleep");
        hangs.arg("3600");
        let error = answer(hangs, Duration::from_millis(100)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        // One that ends has all the time it needs.
        let mut says = Command::new("echo");
        says.arg("4242").stdout(Stdio::piped());
        let said = answer(says, Duration::from_secs(3600)).unwrap();
        assert!(said.status.success());
        assert_eq!(said.stdout, b"4242\n");
    }

    #[test]
    fn the_owners_line_is_the_version_and_how_it_ended() {
        let layout = Layout::new(Path::new("/state"));
        let line = |outcome: &Outcome| words(outcome, &layout).0;
        assert_eq!(line(&outcome(State::Live)), "atm 1.2.3 (0123456789ab) live");
        assert_eq!(
            line(&outcome(State::RolledBack)),
            "atm 1.2.3 (0123456789ab) rolled back"
        );
        assert_eq!(
            line(&outcome(State::NotInstalled)),
            "atm 1.2.3 (0123456789ab) not installed"
        );
        assert_eq!(
            line(&outcome(State::Started)),
            "atm 1.2.3 (0123456789ab) update interrupted"
        );
        // Stopped before the commit was written out: its version is not known.
        let mut early = outcome(State::NotInstalled);
        early.version = None;
        assert_eq!(line(&early), "atm (0123456789ab) not installed");
        // Stopped seat warnings are counted on the line; their text goes only in the details.
        let mut warned = outcome(State::Live);
        warned.seat_warnings = vec!["one: gone".to_owned(), "two: gone".to_owned()];
        assert_eq!(
            line(&warned),
            "atm 1.2.3 (0123456789ab) live; 2 stopped seat warnings"
        );
        let details = words(&warned, &layout).1;
        assert!(details.contains("\nStopped seat warnings:\none: gone\ntwo: gone\n"));
    }

    #[test]
    fn those_named_get_the_reason_the_log_and_what_is_on_disk() {
        let layout = Layout::new(Path::new("/state"));
        let mut failed = outcome(State::RolledBack);
        failed.reason = Some("it did not come up".to_owned());
        assert_eq!(
            words(&failed, &layout).1,
            format!(
                "atm update to {ID}: rolled back\nit did not come up\nlog: /state/update/logs/x.log\n\
                 Channel bridges such as atm-wa were not updated."
            )
        );
        // An updater that died after it began to replace the binaries: say so, and where the old ones are.
        let mut died = outcome(State::Started);
        died.swapped = true;
        assert_eq!(
            words(&died, &layout).1,
            format!(
                "atm update to {ID}: update interrupted at step 'health'\n\
                 The installed binaries may be the new ones. The ones that were live are kept under \
                 /state/update/kept\nlog: /state/update/logs/x.log\n\
                 Channel bridges such as atm-wa were not updated."
            )
        );
    }
}

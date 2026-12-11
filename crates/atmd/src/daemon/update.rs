//! `update.install`: the owner has this daemon install one commit of main.
//!
//! Only the owner may ask. An agent is refused before anything of its request is checked or acted on, whatever
//! it may manage: what `atmd` runs decides what every box is, so no grant reaches it. A scoped channel never
//! arrives here: its table of requests in `channel.rs` does not name this one. A channel with no `people` line
//! is the owner, here as everywhere.
//!
//! What this daemon starts itself (a schedule's check command under `sandbox = none`, a usage probe and
//! whatever that runs) has the owner's login and no launcher above it, so everywhere else it is the owner. Here
//! it is refused: the owner did not type it. This holds for what stays below the daemon. A process that leaves
//! it, or an agent with no box that asks systemd itself to run something, is the owner's like any other.
//!
//! The request names one commit by its full id and nothing else about the build: the checkout is the one in the
//! owner's settings, never one the caller picks. The work is done by the updater (`crate::update`), started in a
//! systemd user unit of its own so that restarting this daemon does not stop it.
//!
//! The daemon, not the updater, says how an update ended ([`tell`]): the updater asks it to when it is done, and
//! a daemon that starts looks for an outcome nobody was told. So the owner hears of an update whose updater
//! died, and of one that ended while no daemon was there to ask.

use super::{internal, invalid_params, refused, route, Caller, Daemon};
use crate::update::{
    ended_by, short, Commit, Job, Layout, Outcome, State, SERVICE, UNIT, UNIT_MAX_SECS,
};
use atm_core::address::Address;
use atm_core::message::Draft;
use atm_core::paths::Paths;
use atm_protocol::{code, UpdateInstallParams, UpdateStarted, WireError};
use serde::Deserialize;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const STARTED_HERE: &str =
    "only the owner can update atm: this request comes from a command that atmd started itself";

/// How long systemd has to answer a question. One that hangs would otherwise hold the request, and with it the
/// claim that keeps a second update out.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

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
    started_here: bool,
    p: UpdateInstallParams,
) -> Result<UpdateStarted, WireError> {
    let Caller::Person(_) = caller else {
        return Err(refused("only the owner can update atm"));
    };
    if started_here {
        return Err(refused(STARTED_HERE));
    }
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
    // The new run writes over the last one's outcome: say first how that ended, if nobody was told.
    tell(d).map_err(internal)?;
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
fn answer(mut command: Command, within: Duration) -> io::Result<Output> {
    let mut child = command.stdin(Stdio::null()).process_group(0).spawn()?;
    match ended_by(&mut child, Instant::now() + within)? {
        Some(_) => child.wait_with_output(),
        None => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("no answer within {} s", within.as_secs()),
        )),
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
    let ran = answer(command, ANSWER_WITHIN).map_err(|error| {
        // Not known to have started or not: the log of this commit, or a second try, says which.
        internal(format!("cannot run systemd-run: {error}"))
    })?;
    if ran.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&ran.stderr);
    let why = why.lines().next().unwrap_or("systemd-run failed");
    // systemd names the unit when it already exists: an updater is still running. Anything else is its own
    // failure, and no reason to wait for an update to end.
    let kind = if why.contains(&format!("{UNIT}.service")) {
        code::CONFLICT
    } else {
        code::INTERNAL
    };
    Err(WireError::new(
        kind,
        format!("cannot start the updater: {why}"),
    ))
}

/// `update.report`: the updater has ended and asks the daemon to say so.
pub(super) fn report(d: &Daemon, caller: &Caller, started_here: bool) -> Result<(), WireError> {
    let Caller::Person(_) = caller else {
        return Err(refused("only the owner can update atm"));
    };
    if started_here {
        return Err(refused(STARTED_HERE));
    }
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
            if let Some(_lock) = layout.try_lock()? {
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
    let _lock = match (outcome.state, layout.try_lock()?) {
        // The updater holds the lock: it is at work and will ask when it is done.
        (State::Started, None) => return Ok(()),
        (_, lock) => lock,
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
    let line = match &outcome.version {
        Some(version) => format!("atm {version} ({id}) {state}"),
        None => format!("atm ({id}) {state}"),
    };
    let mut details = format!("atm update to {}: {state}", outcome.commit);
    if outcome.state == State::Started {
        details.push_str(&format!(" at step '{}'", outcome.step));
    }
    if let Some(reason) = &outcome.reason {
        details.push_str(&format!("\n{reason}"));
    }
    if outcome.swapped && outcome.state != State::Live {
        details.push_str(&format!(
            "\nThe installed binaries may be the new ones. The ones that were live are kept under {}",
            layout.dir().join("kept").display()
        ));
    }
    details.push_str(&format!("\nlog: {}", outcome.log.display()));
    details.push_str("\nChannel bridges such as atm-wa were not updated.");
    (line, details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";

    fn outcome(state: State) -> Outcome {
        Outcome {
            commit: ID.to_owned(),
            state,
            step: "health".to_owned(),
            version: Some("1.2.3".to_owned()),
            reason: None,
            swapped: false,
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

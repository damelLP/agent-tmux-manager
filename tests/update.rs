//! `update.install` through a private atmd: who may ask, what is asked of systemd, and what is refused before
//! anything is started. systemd is a pair of stand-ins on the daemon's PATH; nothing here reaches a real unit.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::CallError;
use atm_core::address::Address;
use atm_core::message::Message;
use atmd::update::{ChannelOutcome, Layout, Outcome, SeatPreflight, State};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use support::{Atmd, Sandbox};

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// Says what it was asked, and answers the main pid question from a file the test writes.
const SYSTEMCTL: &str = r#"#!/bin/sh
echo "systemctl: $*" >> "$FAKE_LOG"
case "$*" in *MainPID*) cat "$(dirname "$0")/../main-pid" 2>/dev/null ;; esac
exit 0
"#;

/// Says what it was asked to run, one argument after another, and runs nothing. Its version, and a start that
/// fails, are files the test writes.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
ctl=$(dirname "$0")/..
if [ "$1" = --version ]; then
    if [ -e "$ctl/systemd-version" ]; then cat "$ctl/systemd-version"; else echo "systemd 257 (257.1)"; fi
    exit 0
fi
if [ -e "$ctl/start-fails" ]; then cat "$ctl/start-fails" >&2; exit 1; fi
{ printf 'systemd-run:'; for arg in "$@"; do printf ' [%s]' "$arg"; done; echo; } >> "$FAKE_LOG"
exit 0
"#;

/// Runs what it is asked to run, there and then, and returns when the updater has ended. As a unit is, the
/// updater is no child of the daemon: it starts once the shell that started it is gone, and this script waits
/// for the pipe it holds to close.
const SYSTEMD_RUN_NOW: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "systemd 257 (257.1)"; exit 0; fi
while [ "$1" != "--" ]; do shift; done
shift
(
    mid=$(exec sh -c 'echo "$PPID"')
    sh -c 'while [ "$(cut -d" " -f4 "/proc/$$/stat")" = "$0" ]; do :; done; exec "$@"' "$mid" "$@" \
        3>&1 > "$FAKE_LOG.updater" 2>&1 &
) | cat > /dev/null
exit 0
"#;

/// Cargo's stand-in for a commit whose first step fails.
const CARGO_FAILS: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/../cargo.log"
exit 1
"#;

struct Rig {
    sb: Sandbox,
    _daemon: Atmd,
    repo: PathBuf,
}

fn stand_in(sb: &Sandbox, name: &str, script: &str) {
    support::write_executable(
        &sb.dir.path().join("bin").join(name),
        script.as_bytes(),
        0o755,
    );
}

impl Rig {
    /// A daemon that systemd says is the service, with a checkout in its settings.
    fn new() -> Self {
        Self::with(Sandbox::new(), true)
    }

    fn with(sb: Sandbox, repo_set: bool) -> Self {
        Self::started(sb, repo_set, |sb| sb.atmd(&[]))
    }

    /// `start` starts the daemon once the stand-ins, the checkout and the settings are in place.
    fn started(sb: Sandbox, repo_set: bool, start: impl FnOnce(&Sandbox) -> Atmd) -> Self {
        stand_in(&sb, "systemctl", SYSTEMCTL);
        stand_in(&sb, "systemd-run", SYSTEMD_RUN);
        let repo = sb.dir.path().join("checkout");
        fs::create_dir(&repo).unwrap();
        fs::create_dir_all(&sb.paths.root).unwrap();
        if repo_set {
            set_repo(&sb, &repo.display().to_string());
        }
        let daemon = start(&sb);
        let rig = Self {
            sb,
            _daemon: daemon,
            repo,
        };
        rig.main_pid(&rig._daemon.child.id().to_string());
        rig
    }

    /// A file beside the stand-ins that one of them reads.
    fn mark(&self, name: &str, text: &str) {
        fs::write(self.sb.dir.path().join(name), text).unwrap();
    }

    /// What systemd answers when asked for the service's main pid.
    fn main_pid(&self, answer: &str) {
        fs::write(self.sb.dir.path().join("main-pid"), answer).unwrap();
    }

    /// The updater that was started has come and gone, and what it left is told and forgotten: the next
    /// update finds none on its way. The stand-in for systemd-run starts none.
    fn ended(&self) {
        let mark = self.sb.paths.root.join("update/outcome.json");
        let left: Outcome = serde_json::from_slice(&fs::read(&mark).unwrap()).unwrap();
        assert_eq!((left.state, left.step.as_str()), (State::Started, "queued"));
        fs::remove_file(mark).unwrap();
    }

    fn install(&self, params: Value) -> Result<Value, (String, String)> {
        match self.sb.call("update.install", params) {
            Ok(value) => Ok(value),
            Err(CallError::Daemon(error)) => Err((error.code, error.message)),
            Err(other) => panic!("{other:?}"),
        }
    }

    fn refused(&self, params: Value, code: &str, said: &str) {
        let (got, message) = self.install(params).expect_err("the update was started");
        assert_eq!(got, code, "{message}");
        assert!(message.contains(said), "{message}");
        assert_eq!(
            self.sb.logged("systemd-run"),
            [""; 0],
            "an updater was started"
        );
    }

    /// Every stored message, oldest first.
    fn history(&self) -> Vec<Message> {
        let printed = self.sb.atm(&["history", "--json"]);
        assert!(printed.status.success(), "{printed:?}");
        String::from_utf8(printed.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn owner() -> Address {
    Address::Person(atmd::procid::own_login().unwrap())
}

fn agent(name: &str) -> Address {
    Address::Agent(name.to_owned())
}

/// An outcome as an updater leaves it.
fn outcome(sb: &Sandbox, state: State, notify: &[&str]) -> Outcome {
    Outcome {
        commit: ID.to_owned(),
        run_id: None,
        state,
        step: "health".to_owned(),
        version: Some("1.2.3".to_owned()),
        reason: Some("it did not come up".to_owned()),
        seat_warnings: Vec::new(),
        swapped: false,
        channels: None,
        log: sb.paths.root.join("update/logs/x.log"),
        notify: notify.iter().map(|name| name.parse().unwrap()).collect(),
        told: false,
    }
}

fn left_by_an_updater(sb: &Sandbox, outcome: &Outcome) -> Layout {
    let layout = Layout::new(&sb.paths.root);
    layout.create().unwrap();
    outcome.save(&layout).unwrap();
    layout
}

/// What an agent's raw request for `method` is answered, as one line.
const RAW_REQUEST: &str = r#"
import os, socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["ATM_CORE_HOME"] + "/run/atmd.sock")
params = sys.argv[2] if len(sys.argv) > 2 else "{}"
s.sendall(('{"id":"1","method":"%s","params":%s}\n' % (sys.argv[1], params)).encode())
print(s.makefile().readline().strip())
"#;

fn set_repo(sb: &Sandbox, repo: &str) {
    fs::write(
        sb.paths.root.join("config.toml"),
        format!("[update]\nrepo = {}\n", json!(repo)),
    )
    .unwrap();
}

/// One more commit on main of the checkout at `repo`, with this subject; its id.
fn commit(repo: &Path, subject: &str) -> String {
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .current_dir(repo)
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    if !repo.join(".git").exists() {
        git(&["init", "--quiet", "--initial-branch=main"]);
    }
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace.package]\nversion = \"9.9.9\"\n",
    )
    .unwrap();
    fs::write(repo.join("subject"), subject).unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", subject]);
    git(&["rev-parse", "HEAD"])
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn canonical(path: &Path) -> String {
    fs::canonicalize(path).unwrap().display().to_string()
}

fn seat_check(sb: &Sandbox, path: &std::ffi::OsStr) -> Command {
    let state = &sb.paths.root;
    let mut command = Command::new(env!("CARGO_BIN_EXE_atmd"));
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", sb.user_home())
        .env("ATM_CORE_HOME", state)
        .env("ATM_CORE_BWRAP", "/bin/true")
        .env("TMPDIR", state.join("update"))
        .arg(atmd::update::CHECK_SEATS_ARG)
        .arg(state)
        .arg(env!("CARGO_BIN_EXE_atm"));
    command
}

fn seat_report(sb: &Sandbox, path: &std::ffi::OsStr) -> SeatPreflight {
    let output = seat_check(sb, path)
        .env(atmd::update::CHECK_SEATS_REPORT, "2")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn checked_seats(sb: &Sandbox, path: &std::ffi::OsStr) -> Vec<String> {
    let report = seat_report(sb, path);
    assert!(report.blocking.is_empty(), "{report:?}");
    report.warnings
}

#[test]
fn registry_records_decide_which_saved_seat_refusals_block() {
    let sb = Sandbox::new();
    let daemon = sb.atmd(&[]);
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    sb.call("seat.new", json!({"name": "worker", "dir": work}))
        .unwrap();
    sb.call("start", json!({"seat": "worker", "dir": work}))
        .unwrap();
    let name = "worker".parse().unwrap();
    let record = sb.paths.record(&support::agent_id("worker"));
    let saved = fs::read(&record).unwrap();
    fs::write(sb.paths.seat_config(&name), "dir = '~/gone'\n").unwrap();
    let path = sb.dir.path().join("bin");
    let why = "worker: the seat's working folder is not available";
    // The running updater from an older commit doesn't request the structured report.
    let legacy = || {
        let output = seat_check(&sb, path.as_os_str()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        (
            serde_json::from_slice::<Vec<String>>(&output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let running = seat_report(&sb, path.as_os_str());
    assert_eq!(running.blocking, [why]);
    assert!(running.warnings.is_empty());
    assert_eq!(legacy().0, [why]);
    until("the seat never became idle", || {
        let status = sb.atm(&["status", "--json"]);
        std::str::from_utf8(&status.stdout)
            .unwrap()
            .contains("\"state\":\"idle\"")
    });
    sb.call("stop", json!({"id": "worker"})).unwrap();
    let stopped = seat_report(&sb, path.as_os_str());
    assert!(stopped.blocking.is_empty());
    assert_eq!(stopped.warnings, [why]);
    let (legacy_blocking, legacy_log) = legacy();
    assert!(legacy_blocking.is_empty());
    assert!(legacy_log.contains(&format!("stopped seat warning: {why}")));
    // Recovery also begins with a registry record, even while no launcher is alive.
    drop(daemon);
    fs::create_dir_all(record.parent().unwrap()).unwrap();
    fs::write(record, saved).unwrap();
    let recovering = seat_report(&sb, path.as_os_str());
    assert_eq!(recovering.blocking, [why]);
    assert!(recovering.warnings.is_empty());
}

#[test]
fn a_schedule_does_not_make_a_stopped_seat_refusal_blocking() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    sb.call("seat.new", json!({"name": "wake", "dir": work}))
        .unwrap();
    let added = sb.atm(&["schedule", "add", "wake", "--in", "1h", "tick"]);
    assert!(added.status.success(), "{added:?}");
    fs::remove_dir(&work).unwrap();
    let report = seat_report(&sb, sb.dir.path().join("bin").as_os_str());
    assert!(report.blocking.is_empty());
    assert_eq!(
        report.warnings,
        ["wake: the seat's working folder is not available"]
    );
}

#[test]
fn check_only_reads_saved_seats_and_leaves_the_live_state_alone() {
    use std::os::unix::{fs::MetadataExt, net::UnixListener};

    #[derive(Debug, PartialEq, Eq)]
    struct Entry {
        path: PathBuf,
        inode: u64,
        mode: u32,
        mtime: (i64, i64),
        ctime: (i64, i64),
        data: Vec<u8>,
    }

    fn snapshot(path: &Path, into: &mut Vec<Entry>) {
        let meta = fs::symlink_metadata(path).unwrap();
        let data = if meta.is_file() {
            fs::read(path).unwrap()
        } else if meta.is_symlink() {
            fs::read_link(path)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else {
            Vec::new()
        };
        into.push(Entry {
            path: path.to_owned(),
            inode: meta.ino(),
            mode: meta.mode(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
            data,
        });
        if meta.is_dir() {
            let mut children: Vec<_> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            for child in children {
                snapshot(&child, into);
            }
        }
    }

    let sb = Sandbox::new();
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    let state = &sb.paths.root;
    fs::create_dir_all(sb.paths.run()).unwrap();
    fs::create_dir(state.join("update")).unwrap();
    let socket = UnixListener::bind(sb.paths.socket()).unwrap();
    socket.set_nonblocking(true).unwrap();
    let runtime = sb.paths.seat_runtime(&support::agent_id("ready"));
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("marker"), "existing launch settings").unwrap();
    let state_snapshot = || {
        let mut entries = Vec::new();
        snapshot(state, &mut entries);
        entries
    };
    let save = |name: &str, settings: &str| {
        let name = name.parse().unwrap();
        fs::create_dir_all(sb.paths.seat(&name)).unwrap();
        fs::write(sb.paths.seat_config(&name), settings).unwrap();
    };
    save("ready", "dir = '~/work'\n");
    save("gone", "dir = '~/missing'\n");
    save("grant", "dir = '~/work'\n[sandbox]\nrw = ['~/missing']\n");
    let check = || {
        let before = state_snapshot();
        let path =
            std::env::join_paths([sb.dir.path().join("bin"), PathBuf::from("/usr/bin")]).unwrap();
        let refusals = checked_seats(&sb, &path);
        assert_eq!(state_snapshot(), before);
        assert_eq!(
            socket.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        refusals
    };
    let refusals = check();
    assert_eq!(refusals.len(), 2, "{refusals:?}");
    assert!(
        refusals[0].starts_with("gone: the seat's working folder is not available"),
        "{refusals:?}"
    );
    assert!(refusals[1].starts_with("grant: "), "{refusals:?}");
    save("gone", "dir = '~/work'\n");
    save("grant", "dir = '~/work'\n");
    assert!(check().is_empty());
    // Moving generation out of state must not make a bad runtime destination pass the check.
    fs::rename(&runtime, runtime.with_file_name("old")).unwrap();
    std::os::unix::fs::symlink(&work, &runtime).unwrap();
    assert_eq!(
        check(),
        ["ready: the seat runtime must be in a real directory inside atm state"]
    );
}

#[test]
fn an_unboxed_seat_needs_a_harness_on_path_but_preflight_does_not_execute_it() {
    use std::ffi::OsStr;

    let sb = Sandbox::new();
    let work = sb.user_home().join("work");
    fs::create_dir_all(work.join("bin")).unwrap();
    fs::write(work.join("marker"), "not run").unwrap();
    let harness = work.join("bin/claude");
    let script = b"#!/bin/sh\necho run > marker\n";
    support::write_executable(&harness, script, 0o755);
    let name = "worker".parse().unwrap();
    fs::create_dir_all(sb.paths.seat(&name)).unwrap();
    fs::write(sb.paths.seat_config(&name), "dir = '~/work'\n").unwrap();
    fs::write(sb.paths.config(), "[sandbox]\nprovider = 'none'\n").unwrap();
    let _daemon = sb.atmd(&[("PATH", "missing-bin")]);
    let err = sb
        .call("start", json!({"seat": "worker", "dir": work}))
        .unwrap_err();
    let reason = "claude is not on atmd's PATH";
    assert!(
        matches!(err, CallError::Daemon(ref e) if e.code == "refused" && e.message == reason),
        "{err:?}"
    );
    assert_eq!(
        checked_seats(&sb, OsStr::new("missing-bin")),
        [format!("worker: {reason}")]
    );
    assert!(checked_seats(&sb, OsStr::new("bin")).is_empty());
    // SAFETY: geteuid has no arguments. Root can execute this file using any execute bit.
    if unsafe { libc::geteuid() } != 0 {
        support::write_executable(&harness, script, 0o655);
        assert_eq!(
            checked_seats(&sb, OsStr::new("bin")),
            [format!("worker: {reason}")]
        );
    }
    assert_eq!(fs::read_to_string(work.join("marker")).unwrap(), "not run");
}

#[test]
fn temporary_login_limits_do_not_refuse_an_update() {
    let sb = Sandbox::new();
    let work = sb.user_home().join("work");
    fs::create_dir(&work).unwrap();
    let logins = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let [first, second] = ["first", "second"].map(|name| logins.path().join(name));
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let marks = [
        sb.user_home().join(".claude"),
        first.clone(),
        second.clone(),
    ]
    .iter()
    .map(|path| (canonical(path), json!({"observed": 1, "until": u64::MAX})))
    .collect::<serde_json::Map<_, _>>();
    let save = |name: &str, settings: &str| {
        let name = name.parse().unwrap();
        fs::create_dir_all(sb.paths.seat(&name)).unwrap();
        fs::write(sb.paths.seat_config(&name), settings).unwrap();
    };
    save("single", "dir = '~/work'\n");
    save(
        "several",
        &format!(
            "dir = '~/work'\n[sandbox]\nlogins = {}\n",
            json!([first, second])
        ),
    );
    fs::write(
        sb.paths.root.join("login-limits.json"),
        serde_json::to_vec(&marks).unwrap(),
    )
    .unwrap();

    let _daemon = sb.atmd(&[]);
    for (seat, why) in [
        ("single", "login out of usage"),
        ("several", "all allowed logins out of usage"),
    ] {
        let err = sb
            .call("start", json!({"seat": seat, "dir": work}))
            .unwrap_err();
        assert!(
            matches!(err, CallError::Daemon(ref e) if e.code == "refused" && e.message.starts_with(why)),
            "{err:?}"
        );
    }
    let path = sb.dir.path().join("bin");
    assert!(checked_seats(&sb, path.as_os_str()).is_empty());
    // Ignoring the temporary marks does not ignore broken login paths.
    fs::remove_dir(&second).unwrap();
    let refusals = checked_seats(&sb, path.as_os_str());
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    assert!(refusals[0].starts_with("several: "), "{refusals:?}");
}

#[test]
fn the_owner_starts_an_updater_for_exactly_the_commit_named() {
    let rig = Rig::new();
    let started = rig
        .install(json!({"commit": ID, "notify": ["lead", "@ada"]}))
        .unwrap();
    let state = canonical(&rig.sb.paths.root);
    assert_eq!(
        started,
        json!({"commit": ID, "unit": "atm-update", "log": format!("{state}/update/logs/{ID}.log")})
    );
    // The updater is the daemon's own binary, told the commit, the state folder, the checkout of the owner's
    // settings and whom to tell: nothing else, and nothing of the request but the commit and the names.
    let asked = rig.sb.logged("systemd-run");
    assert_eq!(asked.len(), 1, "{asked:?}");
    let tail = format!(
        " [--] [{}] [--update-run] [{ID}] [{state}] [{}] [lead] [@ada]",
        env!("CARGO_BIN_EXE_atmd"),
        canonical(&rig.repo)
    );
    assert!(asked[0].ends_with(&tail), "{asked:?}");
    assert!(asked[0].starts_with("[--user] [--collect] [--quiet] [--unit=atm-update] "));
    // systemd is told to pass the command on as it is.
    assert!(asked[0].contains(" [--expand-environment=no] [--] "));
    // And to end an updater that hangs itself: three hours.
    assert!(asked[0].contains(" [--property=RuntimeMaxSec=10800] "));
    assert_eq!(
        rig.sb.logged("systemctl"),
        ["--user show --property=MainPID --value atmd.service"]
    );

    // From before the unit was started the update is on its way: its updater has not taken the lock yet, and
    // nothing takes it in its place. A look at main fetches nothing, and a second update is refused.
    let on_its_way = json!({"commit": ID, "step": "queued"});
    let status = rig.sb.call("update.status", json!({})).unwrap();
    assert_eq!(status["running"], on_its_way);
    let seen = rig.sb.call("update.candidate", json!({})).unwrap();
    assert_eq!(
        (&seen["running"], &seen["head"]),
        (&on_its_way, &Value::Null)
    );
    assert!(!rig.sb.paths.root.join("update/repo.git").exists());
    let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("conflict", "an update is already running")
    );
    assert_eq!(rig.sb.logged("systemd-run").len(), 1);
    assert!(
        rig.history().is_empty(),
        "nobody is told of an update that is on its way"
    );
    rig.ended();

    let printed = rig.sb.atm(&["update", ID]);
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8_lossy(&printed.stdout),
        format!(
            "updating to {ID}\nlog: {state}/update/logs/{ID}.log\nThe result arrives as a message. \
             Only channels with a build setting are rebuilt.\n"
        )
    );
}

#[test]
fn an_agent_is_refused_whatever_it_may_manage() {
    let rig = Rig::with(Sandbox::scripted(), true);
    let sb = &rig.sb;
    let dir = sb.dir.path();
    sb.call(
        "start",
        json!({"id": "worker", "dir": dir, "harness": "claude"}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": dir, "manage": true, "harness": "claude"}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": dir}))
        .unwrap();
    let record: Value =
        serde_json::from_slice(&fs::read(sb.paths.record(&support::agent_id("mgr"))).unwrap())
            .unwrap();
    assert_eq!(record["manage"], true, "{record}");
    assert_eq!(record["grants"]["manage"], true, "{record}");

    let raw = dir.join("raw.py");
    fs::write(&raw, RAW_REQUEST).unwrap();
    for agent in ["worker", "mgr"] {
        let script = format!(
            "run $ATM update {ID} 2>&1 ; run python3 {} update.report ; say done",
            raw.display()
        );
        let sent = sb.atm(&["send", "--wait", agent, &script]);
        assert!(sent.status.success(), "{sent:?}");
    }
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 4, "{ran:?}");
    for result in ran {
        assert!(
            result.ends_with(" -> 1: atm: only the owner can update atm")
                || result.ends_with(
                    r#" -> 0: {"id":"1","error":{"code":"refused","message":"only the owner can update atm"}}"#
                ),
            "{result}"
        );
    }
    // Refused before anything else: systemd was not even asked who the service is.
    assert_eq!(sb.logged("systemctl"), [""; 0]);
    assert_eq!(sb.logged("systemd-run"), [""; 0]);
}

/// A schedule's check command under `sandbox = none` is a plain child of the daemon with the owner's login: the
/// owner everywhere else, and not here.
#[test]
fn a_command_the_daemon_started_itself_is_refused() {
    let rig = Rig::started(Sandbox::new(), true, |sb| {
        let config = sb.paths.root.join("config.toml");
        let update = fs::read_to_string(&config).unwrap();
        fs::write(&config, format!("{update}[sandbox]\nprovider = 'none'\n")).unwrap();
        let absent = sb.dir.path().join("missing-bwrap");
        sb.atmd(&[
            ("ATM_CORE_BWRAP", absent.to_str().unwrap()),
            ("ATM_CORE_REPEAT_FLOOR_MS", "1000"),
        ])
    });
    let sb = &rig.sb;
    let work = sb.user_home().join("work");
    fs::create_dir_all(&work).unwrap();
    sb.call("seat.new", json!({"name": "checker", "dir": "~/work"}))
        .unwrap();
    // The answer is moved into place once it is whole. `update.report` is no command of `atm`: it is asked raw.
    let raw = sb.dir.path().join("raw.py");
    fs::write(&raw, RAW_REQUEST).unwrap();
    let check = format!(
        "{} update {ID} > answer.part 2>&1; python3 {} update.report >> answer.part 2>&1; \
         mv answer.part answer",
        env!("CARGO_BIN_EXE_atm"),
        raw.display()
    );
    let added = sb.atm(&[
        "schedule", "add", "--every", "1s", "--check", &check, "checker", "never",
    ]);
    assert!(added.status.success(), "{added:?}");

    let answer = work.join("answer");
    until("the check never ran", || answer.is_file());
    let refusal =
        "only the owner can update atm: this request comes from a command that atmd started itself";
    assert_eq!(
        fs::read_to_string(&answer).unwrap(),
        format!(
            "atm: {refusal}\n{{\"id\":\"1\",\"error\":{{\"code\":\"refused\",\"message\":\"{refusal}\"}}}}\n"
        )
    );
    // Refused before anything else: systemd was not even asked who the service is.
    assert_eq!(sb.logged("systemctl"), [""; 0]);
    assert_eq!(sb.logged("systemd-run"), [""; 0]);
    // The same request typed by the owner is taken.
    rig.install(json!({"commit": ID})).unwrap();
}

/// What the owner is shown before he says yes comes from the daemon's own fetch of main, and a yes to what is
/// no longer the head of main installs nothing.
#[test]
fn the_head_of_main_is_shown_and_only_it_is_installed_on_a_tap() {
    let rig = Rig::new();
    let first = commit(&rig.repo, "one");
    let second = commit(&rig.repo, "two: the head");
    let state = canonical(&rig.sb.paths.root);

    let seen = rig.sb.call("update.candidate", json!({})).unwrap();
    // The test's daemon was built with no commit stamp, so nothing can be said of the distance.
    assert_eq!(
        seen,
        json!({
            "version": env!("CARGO_PKG_VERSION"), "commit": null, "running": null, "last": null,
            "head": {"commit": second, "subject": "two: the head", "ahead": null},
        })
    );
    assert_eq!(
        rig.sb.call("update.status", json!({})).unwrap(),
        json!({"version": env!("CARGO_PKG_VERSION"), "commit": null, "running": null, "last": null})
    );
    // Looking starts nothing and asks systemd nothing.
    assert_eq!(rig.sb.logged("systemd-run"), [""; 0]);
    assert_eq!(rig.sb.logged("systemctl"), [""; 0]);

    // Main moves on after he looked: the tap on what he saw is refused, and says where main is.
    let third = commit(&rig.repo, "three");
    rig.refused(
        json!({"commit": second, "head": true}),
        "conflict",
        &format!("main has moved to {third} (three): look again"),
    );
    // So is a tap on a commit that never was the head he could have been shown.
    rig.refused(
        json!({"commit": first, "head": true}),
        "conflict",
        "main has moved to",
    );
    // The head itself is installed, as exactly that commit.
    rig.install(json!({"commit": third, "head": true})).unwrap();
    let asked = rig.sb.logged("systemd-run");
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].ends_with(&format!(
            " [--update-run] [{third}] [{state}] [{}]",
            canonical(&rig.repo)
        )),
        "{asked:?}"
    );
    // A command still names any commit of main: only a tap is held to the head.
    rig.ended();
    rig.install(json!({"commit": first})).unwrap();

    // While an updater is at work nothing is fetched: the answer says what it is working on.
    let mut running = outcome(&rig.sb, State::Started, &[]);
    running.commit = third.clone();
    running.step = "checks".to_owned();
    let layout = left_by_an_updater(&rig.sb, &running);
    let held = layout
        .lock_within(Duration::from_secs(60))
        .unwrap()
        .expect("the lock is free");
    commit(&rig.repo, "four");
    let seen = rig.sb.call("update.candidate", json!({})).unwrap();
    assert_eq!(seen["head"], Value::Null);
    assert_eq!(seen["running"], json!({"commit": third, "step": "checks"}));
    held.unlock().unwrap();
    drop(held);
    // It ended: the state says how, in the owner's line.
    let mut ended = outcome(&rig.sb, State::RolledBack, &[]);
    ended.commit = third.clone();
    left_by_an_updater(&rig.sb, &ended);
    let status = rig.sb.call("update.status", json!({})).unwrap();
    assert_eq!(status["running"], Value::Null);
    assert_eq!(
        status["last"]["line"],
        format!("atm 1.2.3 ({}) rolled back", atmd::update::short(&third))
    );
    assert_eq!(status["last"]["reason"], "it did not come up");
}

/// Only a channel whose settings mark it may update: every other bridge that acts as the owner is refused all
/// four requests, as a WhatsApp bridge would be.
#[test]
fn a_channel_updates_only_if_its_settings_mark_it() {
    let sb = Sandbox::new();
    let dir = sb.dir.path().to_path_buf();
    let rig = Rig::started(sb, true, |sb| {
        // Each bridge asks the four requests, writes the answers down, and then idles as a bridge does.
        let raw = dir.join("raw.py");
        fs::write(&raw, RAW_REQUEST).unwrap();
        let bridge = dir.join("bridge.sh");
        let script = format!(
            "out={dir}/$1.answers\n\
             for method in update.candidate update.status update.report; do python3 {raw} $method; done \
             > $out.part 2>&1\n\
             python3 {raw} update.install \"{{\\\"commit\\\":\\\"$(cat {dir}/head)\\\",\\\"head\\\":true}}\" \
             >> $out.part 2>&1\n\
             mv $out.part $out\nexec tail -f /dev/null\n",
            dir = dir.display(),
            raw = raw.display()
        );
        fs::write(&bridge, script).unwrap();
        let config = sb.paths.root.join("config.toml");
        let update = fs::read_to_string(&config).unwrap();
        let channel = |name: &str, mark: &str| {
            format!(
                "[[channel]]\nname = '{name}'\ncommand = '/bin/sh'\nargs = ['{}', '{name}']\n{mark}",
                bridge.display()
            )
        };
        fs::write(
            &config,
            format!(
                "{update}{}{}",
                channel("web", "update = true\n"),
                channel("relay", "")
            ),
        )
        .unwrap();
        // Both channels start with the daemon: what they are to ask about is there before it.
        fs::write(dir.join("head"), commit(&dir.join("checkout"), "the head")).unwrap();
        sb.atmd(&[])
    });
    let head = fs::read_to_string(dir.join("head")).unwrap();
    let answers = |name: &str| {
        let file = dir.join(format!("{name}.answers"));
        until("the bridge never asked", || file.is_file());
        let stopped = rig.sb.atm(&["channel", "stop", name]);
        assert!(stopped.status.success(), "{stopped:?}");
        let text = fs::read_to_string(file).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{text}")))
            .collect();
        lines
    };

    // A bridge like any other: it acts as the owner everywhere else, and here it is refused.
    let refused = answers("relay");
    assert_eq!(refused.len(), 4, "{refused:?}");
    for answer in &refused {
        assert_eq!(
            answer["error"],
            json!({
                "code": "refused",
                "message": "only the owner can update atm: channel 'relay' is not marked for it \
                            (update = true in its [[channel]] table)"
            })
        );
    }

    // The one the owner marked: it is shown the head, and its tap starts the updater for exactly that commit.
    let taken = answers("web");
    assert_eq!(taken.len(), 4, "{taken:?}");
    assert_eq!(taken[0]["result"]["head"]["commit"], head, "{taken:?}");
    assert_eq!(taken[0]["result"]["head"]["subject"], "the head");
    assert_eq!(taken[1]["result"]["running"], Value::Null, "{taken:?}");
    assert_eq!(taken[2]["result"], Value::Null, "{taken:?}");
    assert!(taken[2].get("error").is_none(), "{taken:?}");
    assert_eq!(taken[3]["result"]["commit"], head, "{taken:?}");
    // One updater in all: the marked channel's.
    let asked = rig.sb.logged("systemd-run");
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(
        asked[0].contains(&format!(" [--update-run] [{head}] ")),
        "{asked:?}"
    );
}

/// Whom to tell can stand in the owner's settings, for a request that names nobody: a tap in a browser.
#[test]
fn those_named_in_the_settings_are_told_when_the_request_names_nobody() {
    let rig = Rig::new();
    let config = rig.sb.paths.root.join("config.toml");
    let repo = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{repo}notify = ['lead', '@ada']\n")).unwrap();
    rig.install(json!({"commit": ID})).unwrap();
    rig.ended();
    rig.install(json!({"commit": ID, "notify": ["reviewer"]}))
        .unwrap();
    let asked = rig.sb.logged("systemd-run");
    assert!(asked[0].ends_with(" [lead] [@ada]"), "{asked:?}");
    assert!(
        asked[1].ends_with(&format!(" [{}] [reviewer]", canonical(&rig.repo))),
        "{asked:?}"
    );

    fs::write(&config, format!("{repo}notify = ['#everyone']\n")).unwrap();
    rig.sb.logged("systemd-run");
    let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
    assert_eq!(code, "refused", "{message}");
    assert!(
        message.starts_with("[update].notify takes agents and people, in "),
        "{message}"
    );
}

#[test]
fn only_a_full_commit_id_is_taken() {
    let rig = Rig::new();
    let short = "0123456789ab";
    let upper = ID.to_uppercase();
    for commit in ["main", "HEAD", "origin/main", "", short, upper.as_str()] {
        rig.refused(
            json!({"commit": commit}),
            "invalid_params",
            "full commit id",
        );
    }
    rig.refused(json!({}), "invalid_params", "commit");
    assert_eq!(rig.sb.logged("systemctl"), [""; 0]);
}

#[test]
fn the_checkout_comes_only_from_the_owners_settings() {
    let rig = Rig::with(Sandbox::new(), false);
    // A request cannot name a checkout, or anything else about the build.
    rig.refused(
        json!({"commit": ID, "repo": rig.repo}),
        "invalid_params",
        "unknown field",
    );
    rig.refused(json!({"commit": ID}), "refused", "[update]\nrepo = ");
    set_repo(&rig.sb, "checkout");
    rig.refused(json!({"commit": ID}), "refused", "absolute path");
    set_repo(&rig.sb, "/nonexistent/checkout");
    rig.refused(json!({"commit": ID}), "refused", "not a folder");
    fs::write(
        rig.sb.paths.root.join("config.toml"),
        "[update]\nrepo = \"/\"\ncommand = \"/bin/sh\"\n",
    )
    .unwrap();
    rig.refused(json!({"commit": ID}), "refused", "invalid [update]");

    // Read at the request: once set, no restart is needed.
    set_repo(&rig.sb, &rig.repo.display().to_string());
    rig.install(json!({"commit": ID})).unwrap();
}

#[test]
fn a_daemon_that_is_not_the_service_cannot_update() {
    let rig = Rig::new();
    // Another process is the service's main pid, the service is not running, or systemd says nothing.
    for answer in ["1", "0", ""] {
        rig.main_pid(answer);
        rig.refused(
            json!({"commit": ID}),
            "refused",
            "not the systemd user service atmd.service",
        );
    }
}

/// systemd-run replaces `$NAME` in the command it is given. Since 254 it can be told not to; an older one, or
/// one that does not say what it is, is given no path with a `$` in it.
#[test]
fn a_systemd_that_cannot_be_told_to_leave_the_command_alone_gets_no_dollar() {
    let rig = Rig::new();
    let dollar = rig.sb.dir.path().join("check$HOME");
    fs::create_dir(&dollar).unwrap();
    let plain = rig.repo.display().to_string();
    for version in ["systemd 253 (253.5)\n", "", "something else\n"] {
        rig.mark("systemd-version", version);
        set_repo(&rig.sb, &dollar.display().to_string());
        let started = rig.sb.logged("systemd-run").len();
        let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
        assert_eq!(code, "refused", "{message}");
        assert!(message.contains("would replace the '$'"), "{message}");
        assert_eq!(rig.sb.logged("systemd-run").len(), started);
        // With no `$` it is started, without the switch such a systemd does not have.
        set_repo(&rig.sb, &plain);
        rig.install(json!({"commit": ID})).unwrap();
        rig.ended();
        let asked = rig.sb.logged("systemd-run");
        let last = asked.last().unwrap();
        assert!(!last.contains("expand-environment"), "{last}");
        assert!(
            last.ends_with(&format!(" [{}]", canonical(&rig.repo))),
            "{last}"
        );
    }
    // One that has the switch is given the path as it is.
    rig.mark("systemd-version", "systemd 254 (254.1)\n");
    set_repo(&rig.sb, &dollar.display().to_string());
    rig.install(json!({"commit": ID})).unwrap();
    let asked = rig.sb.logged("systemd-run");
    let last = asked.last().unwrap();
    assert!(
        last.ends_with(&format!(
            " [--expand-environment=no] [--] [{}] [--update-run] [{ID}] [{}] [{}]",
            env!("CARGO_BIN_EXE_atmd"),
            canonical(&rig.sb.paths.root),
            canonical(&dollar)
        )),
        "{last}"
    );
}

/// systemd refuses a second unit of the updater's name: that is an update still running. Any other failure to
/// start one is not.
#[test]
fn a_start_that_systemd_refuses_is_a_conflict_only_when_the_unit_exists() {
    let rig = Rig::new();
    rig.mark(
        "start-fails",
        "Failed to start transient service unit: Unit atm-update.service was already loaded or has a \
         fragment file.\n",
    );
    let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
    assert_eq!(code, "conflict", "{message}");
    assert!(
        message.starts_with("cannot start the updater: Failed to start transient"),
        "{message}"
    );
    // No update is on its way: the mark that one is has gone again.
    assert!(!rig.sb.paths.root.join("update/outcome.json").exists());

    // And what the last update left stands as it stood.
    let mut last = outcome(&rig.sb, State::RolledBack, &[]);
    last.told = true;
    let layout = left_by_an_updater(&rig.sb, &last);
    rig.mark("start-fails", "Failed to connect to bus: No medium found\n");
    let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
    assert_eq!(code, "internal", "{message}");
    assert_eq!(
        message,
        "cannot start the updater: Failed to connect to bus: No medium found"
    );
    assert_eq!(Outcome::load(&layout).unwrap(), Some(last));
    let status = rig.sb.call("update.status", json!({})).unwrap();
    assert_eq!(status["running"], Value::Null);
    assert_eq!(
        status["last"]["line"],
        "atm 1.2.3 (0123456789ab) rolled back"
    );
}

#[test]
fn an_uncertain_systemd_start_keeps_the_diagnostic_until_the_owner_can_read_it() {
    let mut rig = Rig::new();
    let diagnostic = "Failed to start transient service unit: Connection timed out";
    rig.mark("start-fails", &format!("{diagnostic}\n"));
    let (code, message) = rig.install(json!({"commit": ID})).unwrap_err();
    assert_eq!(code, "timeout", "{message}");
    let layout = Layout::new(&rig.sb.paths.root);
    let queued = Outcome::load(&layout).unwrap().unwrap();
    assert_eq!(
        (queued.state, queued.step.as_str()),
        (State::Started, "queued")
    );
    assert!(queued.reason.unwrap().contains(diagnostic));

    // No clock waits: advance the file past its queue window, then read the diagnostic through status.
    fs::File::options()
        .write(true)
        .open(layout.dir().join("outcome.json"))
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let status = rig.sb.call("update.status", json!({})).unwrap();
    assert!(status["running"].is_null());
    let reason = status["last"]["reason"].as_str().unwrap();
    assert!(reason.contains(diagnostic), "{reason}");
    assert!(
        reason.contains("journalctl --user -u atm-update"),
        "{reason}"
    );

    rig._daemon.child.kill().unwrap();
    rig._daemon.child.wait().unwrap();
    let log = rig._daemon.stderr();
    assert!(log.contains(diagnostic), "{log}");
}

#[test]
fn a_second_update_is_refused_while_an_updater_holds_the_lock() {
    let rig = Rig::new();
    let layout = Layout::new(&rig.sb.paths.root);
    layout.create().unwrap();
    let held = layout
        .lock_within(Duration::from_secs(60))
        .unwrap()
        .expect("the lock is free");
    rig.refused(
        json!({"commit": ID}),
        "conflict",
        "an update is already running",
    );
    held.unlock().unwrap();
    drop(held);
    rig.install(json!({"commit": ID})).unwrap();
}

#[test]
fn only_agents_and_people_can_be_told() {
    let rig = Rig::new();
    rig.refused(
        json!({"commit": ID, "notify": ["#everyone"]}),
        "invalid_params",
        "an agent or a person",
    );
    rig.refused(
        json!({"commit": ID, "notify": ["bad name"]}),
        "invalid_params",
        "bad address",
    );
}

#[test]
fn the_daemon_says_once_how_an_update_ended() {
    let rig = Rig::new();
    let dir = rig.sb.dir.path();
    rig.sb
        .call("start", json!({"id": "lead", "dir": dir}))
        .unwrap();
    let mut ended = outcome(&rig.sb, State::RolledBack, &["lead", "absent"]);
    ended.channels = Some(ChannelOutcome {
        rebuilt: vec!["managed".to_owned().try_into().unwrap()],
        not_rebuilt: vec!["manual".to_owned().try_into().unwrap()],
    });
    let warning = "finished: the seat's working folder is not available";
    ended.seat_warnings.push(warning.to_owned());
    let layout = left_by_an_updater(&rig.sb, &ended);
    let status = rig.sb.call("update.status", json!({})).unwrap();
    let summary = "Channels rebuilt: managed; not rebuilt: manual";
    let owner_line = format!(
        "atm 1.2.3 (0123456789ab) rolled back; stopped seat warnings: {warning}; {summary}"
    );
    assert_eq!(status["last"]["line"], owner_line);
    assert_eq!(
        rig.sb.call("update.report", json!({})).unwrap(),
        Value::Null
    );

    let told = rig.history();
    let said: Vec<_> = told
        .iter()
        .map(|m| (m.from.clone(), m.to.clone(), m.notice, m.body.as_str()))
        .collect();
    let details = format!(
        "atm update to {ID}: rolled back\nit did not come up\nStopped seat warnings:\n{warning}\nlog: {}\n{summary}",
        rig.sb.paths.root.join("update/logs/x.log").display()
    );
    // One plain line to the owner, in the name of the first agent named; the reason and the log to those named.
    // An agent that is not running cannot be told, and that keeps nobody else from hearing.
    assert_eq!(
        said,
        [
            (agent("lead"), owner(), true, owner_line.as_str()),
            (owner(), agent("lead"), true, details.as_str()),
            (owner(), agent("absent"), true, details.as_str()),
            (
                agent("absent"),
                owner(),
                true,
                "absent stopped before answering"
            ),
        ]
    );
    assert!(Outcome::load(&layout).unwrap().unwrap().told);

    // Asked again, or started again, it says nothing more.
    rig.sb.call("update.report", json!({})).unwrap();
    assert_eq!(rig.history().len(), 4);
}

/// An outcome file that cannot be read says nothing, and must not keep the owner from updating ever after.
#[test]
fn an_outcome_that_cannot_be_read_is_reported_and_set_aside() {
    let rig = Rig::new();
    let layout = Layout::new(&rig.sb.paths.root);
    layout.create().unwrap();
    let outcome = rig.sb.paths.root.join("update/outcome.json");
    for unreadable in ["", "{\"commit\": 7", "not json at all\n"] {
        fs::write(&outcome, unreadable).unwrap();
        rig.install(json!({"commit": ID})).unwrap();
        // In its place is the mark of the update that was started.
        rig.ended();
        let aside = rig.sb.paths.root.join("update/outcome.unreadable.json");
        assert_eq!(fs::read_to_string(&aside).unwrap(), unreadable);
        let told = rig.history();
        let last = told.last().unwrap();
        assert_eq!(
            (&last.from, &last.to, last.notice),
            (&owner(), &owner(), true)
        );
        assert!(
            last.body
                .starts_with("how the last atm update ended cannot be read (")
                && last
                    .body
                    .ends_with(&format!("); what it left is kept as {}", aside.display())),
            "{}",
            last.body
        );
    }
    assert_eq!(rig.history().len(), 3);
}

#[test]
fn a_daemon_that_starts_tells_of_an_update_that_ended_or_died_without_it() {
    // The updater died: its outcome still says started, and nothing holds the lock.
    let died = Rig::started(Sandbox::new(), true, |sb| {
        left_by_an_updater(sb, &outcome(sb, State::Started, &[]));
        sb.atmd(&[])
    });
    let told = died.history();
    assert_eq!(told.len(), 1, "{told:?}");
    // Nobody was named, so the line is the owner's own note.
    assert_eq!((&told[0].from, &told[0].to), (&owner(), &owner()));
    assert_eq!(told[0].body, "atm 1.2.3 (0123456789ab) update interrupted");

    // The updater is at work across the restart it asked for: it holds the lock, and the daemon waits for it.
    let mut held = None;
    let working = Rig::started(Sandbox::new(), true, |sb| {
        let layout = left_by_an_updater(sb, &outcome(sb, State::Started, &[]));
        held = layout.try_lock().unwrap();
        sb.atmd(&[])
    });
    assert!(held.is_some());
    working.sb.call("update.report", json!({})).unwrap();
    assert_eq!(working.history().len(), 0);
    // It ends, and asks.
    left_by_an_updater(&working.sb, &outcome(&working.sb, State::Live, &[]));
    working.sb.call("update.report", json!({})).unwrap();
    let told = working.history();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].body, "atm 1.2.3 (0123456789ab) live");
    drop(held);
}

/// The whole path through the real binaries, short of a build: the request, the updater as its own process, real
/// git on a real checkout, a first step that fails, and the daemon telling. The daemon and the updater run from
/// a private install folder: an updater replaces the binaries beside its own.
#[test]
fn a_commit_whose_first_step_fails_is_not_installed_and_the_owner_is_told() {
    let sb = Sandbox::new();
    let install = sb.dir.path().join("install");
    fs::create_dir(&install).unwrap();
    let built = Path::new(env!("CARGO_BIN_EXE_atmd")).parent().unwrap();
    let copies: Vec<_> = ["atm", "atmd", "atm-launcher"]
        .into_iter()
        .map(|name| (built.join(name), install.join(name)))
        .collect();
    let pairs: Vec<(&Path, &Path)> = copies
        .iter()
        .map(|(src, dst)| (src.as_path(), dst.as_path()))
        .collect();
    support::copy_executables(&pairs);
    let rig = Rig::started(sb, true, |sb| {
        stand_in(sb, "systemd-run", SYSTEMD_RUN_NOW);
        stand_in(sb, "cargo", CARGO_FAILS);
        sb.atmd_from(&install.join("atmd"), &[])
    });
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .current_dir(&rig.repo)
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "git {args:?}: {done:?}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    fs::write(
        rig.repo.join("Cargo.toml"),
        "[workspace.package]\nversion = \"9.9.9\"\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "--quiet", "-m", "one"]);
    let commit = git(&["rev-parse", "HEAD"]);
    rig.sb
        .call("start", json!({"id": "lead", "dir": rig.sb.dir.path()}))
        .unwrap();

    rig.install(json!({"commit": commit, "notify": ["lead"]}))
        .unwrap();

    let updater = fs::read_to_string(rig.sb.log.with_added_extension("updater")).unwrap();
    let told = rig.history();
    assert_eq!(told.len(), 2, "{told:?}\n{updater}");
    assert_eq!((&told[0].from, &told[0].to), (&agent("lead"), &owner()));
    assert_eq!(
        told[0].body,
        format!("atm 9.9.9 ({}) not installed", atmd::update::short(&commit))
    );
    assert_eq!((&told[1].from, &told[1].to), (&owner(), &agent("lead")));
    assert!(
        told[1].body.starts_with(&format!(
            "atm update to {commit}: not installed\ncargo fetch failed (exit status: 1)\nlog: "
        )),
        "{}",
        told[1].body
    );
    assert!(updater.contains(&format!("{commit} not installed: cargo fetch failed")));
    // The first step failed, so nothing after it ran and nothing was replaced or restarted.
    assert_eq!(
        fs::read_to_string(rig.sb.dir.path().join("cargo.log")).unwrap(),
        "fetch --locked\n"
    );
    for name in ["atm", "atmd", "atm-launcher"] {
        assert_eq!(
            fs::read(install.join(name)).unwrap(),
            fs::read(built.join(name)).unwrap()
        );
    }
    assert!(!rig
        .sb
        .logged("systemctl")
        .iter()
        .any(|asked| asked.contains("restart")));
}

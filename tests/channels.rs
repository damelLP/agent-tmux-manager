//! Private daemons running stand-in bridges (no accounts, real harnesses or live ATM).

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_core::message::{CheckExit, CheckResult, Draft, Firing, FiringCheck, Message};
use atm_core::{address::Address, paths::Paths, procid::ProcId};
use atmd::procid::{stat, Held, ProcIdExt};
use atmd::store::Store;
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};
use support::{Atmd, Sandbox};

const SCRIPT: &str = r#"
import os, signal, subprocess, sys
mode, tag, state, atm = sys.argv[1:]

def term(signal, frame):
    print('TERM ' + tag, flush=True)
    sys.exit(0)

signal.signal(signal.SIGTERM, term)
if mode in ('tree', 'stubborn'):
    def mark(role):
        pid = os.getpid()
        with open('/proc/self/stat') as f:
            start = f.read().rsplit(')', 1)[1].split()[19]
        print(f'proc {role} {pid} {start}', flush=True)

    # A child in the original group, another group in this session, and one that left the
    # session entirely. Two children handle TERM; the last can outlive TERM to exercise KILL.
    worker = '''
import os, signal, sys
role, mode = sys.argv[1:]
def term(signal, frame):
    print('TERM ' + role, flush=True)
    sys.exit(0)
signal.signal(signal.SIGTERM, signal.SIG_IGN if mode == 'stubborn' else term)
pid = os.getpid()
with open('/proc/self/stat') as f:
    start = f.read().rsplit(')', 1)[1].split()[19]
print(f'proc {role} {pid} {start}', flush=True)
while True:
    signal.pause()
'''
    mark('bridge')
    subprocess.Popen([sys.executable, '-c', worker, 'same', 'tree'])
    subprocess.Popen([sys.executable, '-c', worker, 'group', 'tree'], preexec_fn=os.setpgrp)
    subprocess.Popen([sys.executable, '-c', worker, 'session', mode], start_new_session=True)
if mode in ('send', 'default', 'override'):
    atm_env = {key: value for key, value in os.environ.items() if key.startswith('ATM_')}
    expected = {} if mode == 'default' else {'ATM_CORE_HOME': state}
    assert atm_env == expected, atm_env
    assert os.environ['BRIDGE_TEST_ENV'] == 'keep'
    assert os.getcwd() == os.environ['HOME']
    assert sys.stdin.read() == ''
    args = ['send', 'reader', 'hello from a bridge'] if mode == 'send' else ['me']
    subprocess.run([atm, *args], check=True)
print('ready ' + tag, flush=True)
while True:
    signal.pause()
"#;

/// A bridge that tries `atm` commands and logs how each one ended, as `<mode> <label> -> <exit>: <last line>`.
/// The mode is in the line because a channel's log is kept across its starts. A label starting with `read`
/// logs the history lines it printed instead, each as `from>to:body`. `follow` keeps its one command running
/// and logs each history line as it comes. `loop` asks who it is over and over, from the bridge and from a child
/// in a session of its own, and logs `escaped` if the answer is ever anything but its channel.
/// `orphan` runs its commands from a grandchild that has left the bridge's session and lost its parent.
const TRY_SCRIPT: &str = r#"
import json, os, signal, subprocess, sys
atm, mode, commands = sys.argv[1], sys.argv[2], json.loads(sys.argv[3])

def shown(line):
    message = json.loads(line)
    return f"{message['from']}>{message['to']}:{message['body']}"

def attempt(label, args, body=None):
    done = subprocess.run([atm, *args], capture_output=True, text=True,
                          input=body, stdin=subprocess.DEVNULL if body is None else None)
    said = (done.stderr or done.stdout).strip().splitlines()
    said = said[-1] if said else ""
    if label.startswith('read') and done.returncode == 0:
        said = json.dumps([shown(line) for line in done.stdout.splitlines()])
    print(f'{mode} {label} -> {done.returncode}: {said}', flush=True)

if mode == 'orphan':
    gone, hold = os.pipe()
    if os.fork() == 0:
        os.setsid()
        if os.fork() == 0:
            os.close(hold)
            os.read(gone, 1)  # ends when the parent, the last holder of the other end, has exited
            for command in commands:
                attempt(*command)
            print('ready orphan', flush=True)
        os._exit(0)
    os.close(hold)
    os.wait()
elif mode == 'loop':
    role = 'bridge'
    if os.fork() == 0:
        os.setsid()
        role = 'session'
    with open('/proc/self/stat') as f:
        start = f.read().rsplit(')', 1)[1].split()[19]
    asked = False
    while True:
        done = subprocess.run([atm, 'me'], capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if done.returncode == 0 and not done.stdout.startswith('channel '):
            print(f'escaped {role}: {done.stdout.strip()}', flush=True)
        if not asked:
            print(f'proc {role} {os.getpid()} {start}', flush=True)
            asked = True
elif mode == 'follow':
    following = subprocess.Popen([atm, *commands[0][1]], stdout=subprocess.PIPE, text=True, stdin=subprocess.DEVNULL)
    for line in following.stdout:
        print('follow line -> ' + shown(line), flush=True)
else:
    for command in commands:
        attempt(*command)
    print('ready ' + mode, flush=True)
signal.signal(signal.SIGTERM, lambda signal, frame: sys.exit(0))
while True:
    signal.pause()
"#;

#[derive(Deserialize)]
struct Record {
    process: ProcId,
}

struct Desk(Sandbox);

impl Desk {
    fn new() -> Self {
        Self(Sandbox::scripted())
    }

    fn dir(&self) -> PathBuf {
        self.0.paths.root.join("channels")
    }

    fn setup(&self, entries: &[(&str, &str, &[&str])]) {
        Self::write_config(&self.0.paths.root.join("channels.toml"), entries);
    }

    fn write_config(path: &Path, entries: &[(&str, &str, &[&str])]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = entries
            .iter()
            .map(|(name, command, args)| {
                format!(
                    "[[channel]]\nname = {}\ncommand = {}\nargs = {}\n",
                    json!(name),
                    json!(command),
                    json!(args)
                )
            })
            .collect::<String>();
        fs::write(path, text).unwrap();
    }

    fn script_args(&self, mode: &str, tag: &str) -> Vec<String> {
        [
            "-c",
            SCRIPT,
            mode,
            tag,
            self.0.paths.root.to_str().unwrap(),
            atm_exe().to_str().unwrap(),
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn script(&self, name: &str, mode: &str, tag: &str) {
        let args = self.script_args(mode, tag);
        self.setup(&[(name, "/usr/bin/python3", &refs(&args))]);
    }

    /// A channel running [`TRY_SCRIPT`] on `commands`, with a `people` line unless `people` is `None`.
    fn trying<C: serde::Serialize + ?Sized>(
        &self,
        name: &str,
        people: Option<&[&str]>,
        mode: &str,
        commands: &C,
    ) {
        let args = [
            "-c".to_owned(),
            TRY_SCRIPT.to_owned(),
            atm_exe().to_str().unwrap().to_owned(),
            mode.to_owned(),
            json!(commands).to_string(),
        ];
        self.python(name, people, &args);
    }

    fn voice<C: serde::Serialize + ?Sized>(
        &self,
        name: &str,
        people: Option<&[&str]>,
        mode: &str,
        commands: &C,
    ) {
        self.trying(name, people, mode, commands);
        let path = self.0.paths.root.join("channels.toml");
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("scope = 'speaks-for-owner'\n");
        fs::write(path, text).unwrap();
    }

    /// A channel running python3 on `args`, with a `people` line unless `people` is `None`.
    fn python(&self, name: &str, people: Option<&[&str]>, args: &[String]) {
        let people = people.map_or(String::new(), |people| {
            format!("people = {}\n", json!(people))
        });
        let text = format!(
            "[[channel]]\nname = {}\ncommand = \"/usr/bin/python3\"\nargs = {}\n{people}",
            json!(name),
            json!(args)
        );
        fs::write(self.0.paths.root.join("channels.toml"), text).unwrap();
    }

    /// How the command `label` of the bridge started in `mode` ended, once the bridge has logged it.
    fn tried(&self, name: &str, mode: &str, label: &str) -> String {
        let prefix = format!("{mode} {label} -> ");
        self.log(name)
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no '{mode} {label}' in {name}'s log:\n{}", self.log(name)))
            .to_owned()
    }

    fn atm(&self, args: &[&str]) -> String {
        let output = self.0.atm(args);
        assert!(
            output.status.success(),
            "atm {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn log(&self, name: &str) -> String {
        fs::read_to_string(self.dir().join(format!("{name}.log"))).unwrap_or_default()
    }

    fn record(&self, name: &str) -> PathBuf {
        self.dir().join(format!("{name}.pid.json"))
    }

    /// The channel's process, once atmd has written its record: atmd starts channels in the background,
    /// so the record can trail the daemon's start or a `channel start` answer.
    fn pid(&self, name: &str) -> ProcId {
        let mut found = None;
        until(&format!("{name} record"), Duration::from_secs(5), || {
            found = self.load(&self.record(name)).map(|r| r.process);
            found.is_some()
        });
        found.unwrap()
    }

    fn load(&self, path: &Path) -> Option<Record> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    fn ready(&self, name: &str, tag: &str) {
        until(tag, Duration::from_secs(5), || {
            self.log(name).contains(&format!("ready {tag}\n"))
        });
    }

    fn tree(&self, name: &str) -> [ProcId; 4] {
        until(
            "bridge and three child groups",
            Duration::from_secs(5),
            || process_lines(&self.log(name)).count() >= 4,
        );
        let log = self.log(name);
        ["bridge", "same", "group", "session"].map(|role| {
            process_lines(&log)
                .find(|(label, _)| *label == role)
                .unwrap()
                .1
        })
    }
}

fn process_lines(log: &str) -> impl Iterator<Item = (&str, ProcId)> {
    log.lines().filter_map(|line| {
        let [role, pid, start]: [_; 3] = line
            .strip_prefix("proc ")?
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .try_into()
            .ok()?;
        Some((
            role,
            ProcId {
                pid: pid.parse().ok()?,
                start: start.parse().ok()?,
            },
        ))
    })
}

impl Drop for Desk {
    fn drop(&mut self) {
        // A failed assertion may SIGKILL atmd via Atmd::drop; reap/kill any verified survivors.
        let files: Vec<_> = fs::read_dir(self.dir())
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        for entry in &files {
            if entry.path().extension().is_some_and(|ext| ext == "log") {
                for (_, id) in process_lines(&fs::read_to_string(entry.path()).unwrap_or_default())
                {
                    if let Some(held) = Held::open(id).ok().flatten() {
                        let _ = held.signal(libc::SIGKILL);
                    }
                }
            }
        }
        for entry in files {
            if entry.file_name().to_string_lossy().ends_with(".pid.json") {
                if let Some(held) = self
                    .load(&entry.path())
                    .and_then(|r| Held::open(r.process).ok().flatten())
                {
                    // The bridge first: with its keeper gone and no daemon to notice, it would be left running.
                    atmd::procid::kill_tree(held.id().pid);
                    let _ = held.signal(libc::SIGKILL);
                    let _ = held.exited(Duration::from_secs(1));
                }
            }
        }
    }
}

fn refs(values: &[String]) -> Vec<&str> {
    values.iter().map(String::as_str).collect()
}

fn atm_exe() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm")
}

fn until(label: &str, duration: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + duration;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out: {label}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn alive(id: ProcId) -> bool {
    ProcId::of(id.pid) == Some(id)
}

fn shutdown(daemon: &mut Atmd, timeout: Duration) {
    let held = Held::open_pid(daemon.child.id()).unwrap().unwrap();
    held.signal(libc::SIGTERM).unwrap();
    assert!(held.exited(timeout).unwrap(), "timed out: daemon shutdown");
    assert!(
        daemon.child.wait().unwrap().success(),
        "{}",
        daemon.stderr()
    );
}

#[test]
fn backoff_and_log_tail_then_stop_while_restarting() {
    let d = Desk::new();
    d.setup(&[(
        "relay",
        "/bin/sh",
        &["-c", "echo starting; echo 'needs pairing' >&2; exit 2"],
    )]);
    fs::create_dir(d.dir()).unwrap();
    let log = d.dir().join("relay.log");
    let mut old = b"discard this\n".to_vec();
    old.extend(std::iter::repeat_n(b'x', 1024 * 1024 - 15));
    old.extend(b"\nkeep this\n");
    fs::write(&log, old).unwrap();
    let mut daemon = d.0.atmd(&[]);
    for seconds in [1, 2, 4] {
        let expected = format!("relay: restarting in {seconds}s — needs pairing\n");
        until(&expected, Duration::from_secs(5), || {
            d.atm(&["channel", "list"]) == expected
        });
    }
    assert_eq!(d.log("relay").matches("starting\n").count(), 3);
    assert!(!d.log("relay").contains("discard this"));
    let show = d.atm(&["channel", "show", "relay"]);
    assert!(show.contains(&format!("log: {}\n", log.display())));
    assert!(show.contains("keep this\nstarting\nneeds pairing\n"));
    assert!(show.contains("command: \"/bin/sh\" \"-c\""));
    assert!(d.atm(&["list", "--json"]).is_empty());
    assert_eq!(
        d.atm(&["channel", "stop", "relay"]),
        "relay: stopped — needs pairing\n"
    );
    let stopped = d.log("relay");
    thread::sleep(Duration::from_secs(4));
    assert_eq!(d.log("relay"), stopped);
    assert_eq!(
        d.atm(&["channel", "list"]),
        "relay: stopped — needs pairing\n"
    );
    shutdown(&mut daemon, Duration::from_secs(3));
    let mut restarted = d.0.atmd(&[]);
    until("restart clears manual stop", Duration::from_secs(3), || {
        d.log("relay").matches("starting\n").count() > 3
    });
    shutdown(&mut restarted, Duration::from_secs(3));
}

#[test]
fn channel_sends_as_person_and_start_reloads_config() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[
        ("ATM_AGENT", "not-the-caller"),
        ("ATM_SOCKET", "/no-such-socket"),
        ("ATM_EXTRA", "strip"),
        ("BRIDGE_TEST_ENV", "keep"),
    ]);
    assert!(d.atm(&["channel", "list"]).is_empty());
    d.0.call(
        "start",
        json!({"id": "reader", "manage": true, "dir": d.0.dir.path()}),
    )
    .unwrap();
    d.script("relay", "send", "one");
    assert!(d.atm(&["channel", "list"]).is_empty(), "no hot reload");
    assert_eq!(d.atm(&["channel", "start", "relay"]), "relay: running\n");
    d.ready("relay", "one");
    let login = atmd::procid::own_login().unwrap();
    let messages = fs::read_to_string(d.0.paths.log()).unwrap();
    let sent = messages
        .lines()
        .map(|line| serde_json::from_str::<Message>(line).unwrap())
        .find(|msg| msg.body == "hello from a bridge")
        .unwrap();
    assert_eq!(sent.from, Address::Person(login));
    for command in ["list", "show relay", "start relay", "stop relay"] {
        let script = format!(r#"run "$ATM" channel {command} 2>&1 ; say done"#);
        d.atm(&["send", "reader", "--wait", &script]);
    }
    assert_eq!(
        d.0.logged("ran")
            .iter()
            .filter(|line| line.contains(" -> 1: atm: only a person can use channels"))
            .count(),
        4
    );
    d.atm(&["stop", "reader"]);

    let first = d.pid("relay");
    assert_eq!(d.atm(&["channel", "start", "relay"]), "relay: running\n");
    assert_eq!(d.pid("relay"), first, "unchanged start must not double up");
    d.script("relay", "handle", "two");
    assert_eq!(d.atm(&["channel", "start", "relay"]), "relay: running\n");
    d.ready("relay", "two");
    assert!(!alive(first));
    let second = d.pid("relay");
    assert_eq!(
        d.atm(&["channel", "stop", "relay"]),
        "relay: stopped — TERM two\n"
    );
    assert!(!alive(second));
    assert!(!d.record("relay").exists());
    d.atm(&["channel", "start", "relay"]);
    let third = d.pid("relay");
    shutdown(&mut daemon, Duration::from_secs(3));
    assert!(!alive(third));
    assert!(!d.record("relay").exists());
}

/// Every kind of request the command line can make but the three a scoped channel has, one of each.
const NOT_ITS_OWN: &[(&str, &[&str])] = &[
    ("send", &["send", "reader", "as the owner"]),
    ("send fyi", &["send", "--fyi", "reader", "an fyi"]),
    ("list", &["list"]),
    ("status", &["status"]),
    ("usage", &["usage"]),
    ("trace", &["trace", "reader"]),
    ("quiet", &["quiet", "20m"]),
    ("start", &["start", "other"]),
    ("stop", &["stop", "reader"]),
    ("restart", &["restart", "reader"]),
    ("seat show", &["seat", "show", "reader"]),
    ("person add", &["person", "add", "eve", "--reach", "reader"]),
    ("person list", &["person", "list"]),
    ("schedule list", &["schedule", "list"]),
    ("channel list", &["channel", "list"]),
    ("channel stop", &["channel", "stop", "scoped"]),
    ("version", &["version"]),
    (
        "update",
        &["update", "0123456789abcdef0123456789abcdef01234567"],
    ),
];

#[test]
fn a_scoped_channel_is_not_the_owner_and_is_refused_what_is_not_its_own() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[]);
    d.0.call("start", json!({"id": "reader", "dir": d.0.dir.path()}))
        .unwrap();
    d.atm(&["person", "add", "ada", "--reach", "reader"]);
    let stored = fs::read_to_string(d.0.paths.log()).unwrap_or_default();

    d.trying("scoped", Some(&["ada"]), "bridge", NOT_ITS_OWN);
    d.atm(&["channel", "start", "scoped"]);
    d.ready("scoped", "bridge");
    for (label, _) in NOT_ITS_OWN {
        let ended = d.tried("scoped", "bridge", label);
        assert!(
            ended.starts_with("1: atm: channel 'scoped' may not use '"),
            "{label}: {ended}"
        );
    }
    assert!(d
        .atm(&["channel", "show", "scoped"])
        .contains("\nacts as: @ada\n"));

    // A process that left the bridge's session and lost its parent is still the channel: the keeper adopts it.
    d.trying("scoped", Some(&[]), "orphan", NOT_ITS_OWN);
    d.atm(&["channel", "start", "scoped"]);
    d.ready("scoped", "orphan");
    for (label, _) in NOT_ITS_OWN {
        let ended = d.tried("scoped", "orphan", label);
        assert!(
            ended.starts_with("1: atm: channel 'scoped' may not use '"),
            "orphan {label}: {ended}"
        );
    }
    assert!(d
        .atm(&["channel", "show", "scoped"])
        .contains("\nacts as: nobody (an empty people line)\n"));

    // Nothing was stored, added, stopped or started on the way.
    assert_eq!(
        fs::read_to_string(d.0.paths.log()).unwrap_or_default(),
        stored
    );
    assert_eq!(d.atm(&["person", "list"]).lines().count(), 1);
    assert!(d.atm(&["list"]).starts_with("reader "));
    assert_eq!(d.atm(&["channel", "list"]), "scoped: running\n");

    // Without the line the same bridge is the owner, as before.
    d.trying(
        "scoped",
        None,
        "owner",
        &[("me", ["me"]), ("list", ["list"])],
    );
    d.atm(&["channel", "start", "scoped"]);
    d.ready("scoped", "owner");
    assert!(d.tried("scoped", "owner", "me").starts_with("0: "));
    assert!(d.tried("scoped", "owner", "list").starts_with("0: reader "));
    assert!(d
        .atm(&["channel", "show", "scoped"])
        .contains("\nacts as: the owner (no people line: it can do all the owner can)\n"));
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn an_owner_voice_channel_can_relay_but_cannot_manage_atm() {
    let d = Desk::new();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut daemon = d.0.atmd(&[]);
    let dir = d.0.dir.path();
    d.0.call("seat.new", json!({
        "name": "reader", "dir": dir, "voice": "sample-voice", "responsibilities": "not for the bridge"
    })).unwrap();
    d.atm(&["start", "--seat", "reader"]);
    for person in ["ada", "bob"] {
        d.atm(&["person", "add", person, "--reach", "reader"]);
    }
    d.atm(&["send", "--wait", "reader", "say owner-backlog"]);
    d.atm(&[
        "send",
        "--as",
        "@ada",
        "--wait",
        "reader",
        "say guest-backlog",
    ]);
    let unrelated = sent(&d.atm(&["send", "--as", "@bob", "--wait", "reader", "say unrelated"]));

    let mut commands = vec![
        ("me", vec!["me"], None),
        ("seat", vec!["seat", "show", "reader", "--json"], None),
        (
            "read owner",
            vec!["history", "--json", "--last", "1", "--", "reader"],
            None,
        ),
        (
            "read guest",
            vec!["history", "--json", "--last", "1", "--", "@ada", "reader"],
            None,
        ),
        (
            "read unrelated",
            vec!["history", "--json", "--last", "1", "--", "@bob", "reader"],
            None,
        ),
        ("read all", vec!["history", "--json"], None),
        (
            "read after private",
            vec!["history", "--json", "--after", &unrelated],
            None,
        ),
        (
            "send owner",
            vec!["send", "--", "reader"],
            Some("say relayed owner"),
        ),
        (
            "send owner time",
            vec!["send", "--sent-at", "123", "--", "reader"],
            Some("say relayed owner time"),
        ),
        (
            "send guest",
            vec!["send", "--as", "@ada", "--", "reader"],
            Some("say relayed guest"),
        ),
        (
            "send guest time",
            vec!["send", "--as", "@ada", "--sent-at", "456", "--", "reader"],
            Some("say relayed guest time"),
        ),
        (
            "impersonate owner",
            vec!["send", "--as", &owner, "reader", "no"],
            None,
        ),
        (
            "impersonate guest",
            vec!["send", "--as", "@bob", "reader", "no"],
            None,
        ),
        (
            "unlisted guest",
            vec!["send", "--as", "@carol", "reader", "no"],
            None,
        ),
        (
            "guest reach",
            vec!["send", "--as", "@ada", "other", "no"],
            None,
        ),
    ];
    let denied: &[(&str, &[&str])] = &[
        ("list", &["list"]),
        ("add", &["person", "add", "eve", "--reach", "reader"]),
        ("remove", &["person", "remove", "ada"]),
        ("start", &["start", "other"]),
        ("stop", &["stop", "reader"]),
        (
            "seat change",
            &["seat", "update", "reader", "--summary", "no"],
        ),
        ("schedule", &["schedule", "list"]),
        ("usage", &["usage"]),
        ("channel stop", &["channel", "stop", "relay"]),
        (
            "update",
            &["update", "0123456789abcdef0123456789abcdef01234567"],
        ),
        ("peer", &["peer", "off", "other"]),
        ("send to peer", &["send", "reader@other", "no"]),
        ("send to person", &["send", "@ada", "no"]),
        ("send wait", &["send", "--wait", "reader", "no"]),
        ("send fyi", &["send", "--fyi", "reader", "no"]),
        ("reply", &["send", "--reply-to", "m1", "no"]),
        ("edit", &["send", "--edits", "m1", "no"]),
    ];
    commands.extend(
        denied
            .iter()
            .map(|(label, args)| (*label, args.to_vec(), None)),
    );
    d.voice("relay", Some(&["ada", "carol"]), "bridge", &commands);
    d.atm(&["channel", "start", "relay"]);
    until(
        "owner-voice bridge completed its calls",
        Duration::from_secs(30),
        || d.log("relay").contains("ready bridge\n"),
    );
    let ended = |label: &str| d.tried("relay", "bridge", label);
    assert_eq!(
        ended("me"),
        format!("0: channel relay, speaking for {owner} and as @ada")
    );
    assert!(d
        .atm(&["channel", "show", "relay"])
        .contains("acts as: speaks for the owner (restricted)"));
    let restricted = "1: atm: a channel speaking for the owner may only send plain messages to local agents, read its conversations, show seats, and use atm me";
    for (label, _) in denied {
        assert_eq!(ended(label), restricted, "{label}");
    }
    for label in ["impersonate owner", "impersonate guest", "unlisted guest"] {
        assert!(
            ended(label).starts_with("1: atm: channel 'relay' may not speak as "),
            "{label}"
        );
    }
    assert_eq!(ended("guest reach"), "1: atm: @ada may not reach other");
    let seat: atm_core::seat::SeatView =
        serde_json::from_str(ended("seat").strip_prefix("0: ").unwrap()).unwrap();
    assert_eq!(seat.dir, None, "a channel never learns a seat's folder");
    assert_eq!(seat.voice.unwrap().as_str(), "sample-voice");
    assert!(seat.responsibilities.is_empty());
    assert_eq!(
        ended("read owner"),
        format!(r#"0: ["reader>{owner}:owner-backlog"]"#)
    );
    assert_eq!(ended("read guest"), r#"0: ["reader>@ada:guest-backlog"]"#);
    assert_eq!(ended("read unrelated"), "0: []");
    assert_eq!(
        ended("read after private"),
        format!("1: atm: no message '{unrelated}'")
    );
    assert_eq!(
        ended("read all"),
        format!(
            r#"0: ["{owner}>reader:say owner-backlog", "reader>{owner}:owner-backlog", "@ada>reader:say guest-backlog", "reader>@ada:guest-backlog"]"#
        )
    );

    let messages: Vec<Message> = fs::read_to_string(d.0.paths.log())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let relayed: Vec<_> = messages
        .iter()
        .filter_map(|m| {
            m.via_channel.as_ref().map(|channel| {
                assert_eq!(channel.as_str(), "relay");
                assert_eq!(m.to.to_string(), "reader");
                (m.body.as_str(), m.from.to_string(), m.sent_at)
            })
        })
        .collect();
    assert_eq!(
        relayed,
        [
            ("say relayed owner", owner.clone(), None),
            ("say relayed owner time", owner.clone(), Some(123)),
            ("say relayed guest", "@ada".into(), None),
            ("say relayed guest time", "@ada".into(), Some(456)),
        ]
    );
    // These requests are from outside the keeper: the real owner has not lost any power.
    assert_eq!(d.atm(&["me"]).trim(), owner);
    assert!(d.atm(&["list"]).starts_with("reader "));
    assert_eq!(d.atm(&["person", "list"]).lines().count(), 2);

    // The same keeper mechanism with no scope or people line still runs an unrestricted owner bridge.
    d.trying(
        "relay",
        None,
        "owner",
        &[("me", ["me"]), ("list", ["list"])],
    );
    d.atm(&["channel", "start", "relay"]);
    until(
        "unrestricted bridge completed its calls",
        Duration::from_secs(30),
        || d.log("relay").contains("ready owner\n"),
    );
    assert_eq!(d.tried("relay", "owner", "me"), format!("0: {owner}"));
    assert!(d.tried("relay", "owner", "list").starts_with("0: reader "));
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn only_owner_voice_can_read_files_in_its_conversations() {
    let d = Desk::new();
    let path = d.0.dir.path().join("report.txt");
    fs::write(&path, "report bytes\n").unwrap();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let ids = {
        let store = Store::open(&d.0.paths.root).unwrap();
        [owner.as_str(), "@ada", "@bob"].map(|to| {
            store
                .append(Draft {
                    from: "writer".parse().unwrap(),
                    to: to.parse().unwrap(),
                    body: format!("[file] {}", path.display()),
                    reply_to: None,
                    firing: None,
                    blocker: false,
                    fyi: false,
                    notice: false,
                    final_text: false,
                    sent_at: None,
                })
                .unwrap()
                .id
                .to_string()
        })
    };
    let mut daemon = d.0.atmd(&[]);
    d.0.call("start", json!({"id": "writer", "dir": d.0.dir.path()}))
        .unwrap();
    for person in ["ada", "bob"] {
        d.atm(&["person", "add", person, "--reach", "writer"]);
    }
    let [own, guest, unrelated] = ids;
    let get = |id| ["history", "file", id, path.to_str().unwrap()];
    let commands = [
        ("file owner", get(&own)),
        ("file guest", get(&guest)),
        ("file unrelated", get(&unrelated)),
    ];
    d.voice("relay", Some(&["ada"]), "voice-files", &commands);
    d.atm(&["channel", "start", "relay"]);
    d.ready("relay", "voice-files");
    for label in ["file owner", "file guest"] {
        assert_eq!(d.tried("relay", "voice-files", label), "0: report bytes");
    }
    assert_eq!(
        d.tried("relay", "voice-files", "file unrelated"),
        format!("1: atm: no message {unrelated}")
    );
    d.atm(&["channel", "stop", "relay"]);
    d.trying("relay", Some(&["ada"]), "guest-only", &commands);
    d.atm(&["channel", "start", "relay"]);
    d.ready("relay", "guest-only");
    assert_eq!(
        d.tried("relay", "guest-only", "file guest"),
        "1: atm: channel 'relay' may not use 'history.file'"
    );
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn owner_voice_can_attach_files_and_images_without_widening_guest_reach() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[]);
    let work = d.0.dir.path();
    let file = work.join("report.csv");
    let image = work.join("plot.png");
    fs::write(&file, "name,value\na,1\n").unwrap();
    fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let file = file.to_str().unwrap();
    let image = image.to_str().unwrap();
    for id in ["reader", "other"] {
        d.0.call("start", json!({"id": id, "dir": work})).unwrap();
    }
    for person in ["ada", "bob"] {
        d.atm(&["person", "add", person, "--reach", "reader"]);
    }
    let commands = [
        (
            "owner file",
            vec!["send", "--attach", file, "reader", "owner file"],
        ),
        (
            "guest file",
            vec![
                "send",
                "--as",
                "@ada",
                "--sent-at",
                "123",
                "--attach-file",
                file,
                "reader",
                "guest file",
            ],
        ),
        (
            "owner picture",
            vec!["send", "--attach", image, "reader", "owner picture"],
        ),
        (
            "guest picture",
            vec![
                "send",
                "--as",
                "@ada",
                "--attach",
                image,
                "reader",
                "guest picture",
            ],
        ),
        (
            "wrong seat",
            vec![
                "send",
                "--as",
                "@ada",
                "--attach",
                file,
                "other",
                "wrong seat",
            ],
        ),
        (
            "wrong sender",
            vec![
                "send",
                "--as",
                "@bob",
                "--attach",
                file,
                "reader",
                "wrong sender",
            ],
        ),
        (
            "wait",
            vec!["send", "--wait", "--attach", file, "reader", "wait"],
        ),
    ];
    d.voice("relay", Some(&["ada"]), "attachments", &commands);
    d.atm(&["channel", "start", "relay"]);
    d.ready("relay", "attachments");
    let tried = |label| d.tried("relay", "attachments", label);
    for label in ["owner file", "guest file", "owner picture", "guest picture"] {
        let result = tried(label);
        assert!(
            result.starts_with("0: ") && result.ends_with(" sent to reader"),
            "{label}: {result}"
        );
    }
    assert_eq!(tried("wrong seat"), "1: atm: @ada may not reach other");
    assert!(tried("wrong sender").starts_with("1: atm: channel 'relay' may not speak as @bob"));
    assert!(tried("wait")
        .starts_with("1: atm: a channel speaking for the owner may only send plain messages"));

    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let relayed: Vec<_> = fs::read_to_string(d.0.paths.log())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Message>(line).unwrap())
        .filter(|m| {
            m.via_channel
                .as_ref()
                .is_some_and(|ch| ch.as_str() == "relay")
        })
        .map(|m| (m.from.to_string(), m.files.len(), m.images.len(), m.sent_at))
        .collect();
    assert_eq!(
        relayed,
        [
            (owner.clone(), 1, 0, None),
            ("@ada".into(), 1, 0, Some(123)),
            (owner, 0, 1, None),
            ("@ada".into(), 0, 1, None),
        ]
    );

    d.atm(&["channel", "stop", "relay"]);
    d.trying("relay", Some(&["ada"]), "guest-only", &commands);
    d.atm(&["channel", "start", "relay"]);
    d.ready("relay", "guest-only");
    assert_eq!(
        d.tried("relay", "guest-only", "guest file"),
        "1: atm: channel 'relay' may not use 'send.attach'"
    );
    assert!(d
        .tried("relay", "guest-only", "guest picture")
        .starts_with("1: atm: channel 'relay' sends plain messages only"));
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn boxed_bridge_uses_sibling_atm_even_when_daemon_path_lacks_it() {
    let d = Desk::new();
    let install = d.0.dir.path().join("install");
    fs::create_dir(&install).unwrap();
    let atmd = install.join("atmd");
    let atm = install.join("atm");
    support::copy_executable(Path::new(env!("CARGO_BIN_EXE_atmd")), &atmd);
    support::copy_executable(&atm_exe(), &atm);
    let host_path = d.0.dir.path().join("bin"); // Contains only the fake harnesses.
    let mut daemon = d.0.atmd_from(
        &atmd,
        &[
            ("ATM_CORE_BWRAP", "/usr/bin/bwrap"),
            ("PATH", host_path.to_str().unwrap()),
        ],
    );
    let folder = d.0.user_home().join("relay");
    fs::create_dir(&folder).unwrap();
    let args = [
        "-c",
        "import signal, subprocess; subprocess.run(['atm', 'me'], check=True); signal.pause()",
    ];
    fs::write(d.0.paths.config(), format!("[[channel]]\nname = 'relay'\npeople = []\nbox = true\nfolder = {}\ncommand = '/usr/bin/python3'\nargs = {}\n", json!(folder), json!(args))).unwrap();
    let start = || d.0.call("channel.start", json!({"name": "relay"})).unwrap();
    let running = start();
    assert_eq!(running["state"], "running", "{running}");
    until("boxed atm answers", Duration::from_secs(30), || {
        d.log("relay").contains("channel relay,")
    });
    d.atm(&["channel", "stop", "relay"]);

    fs::remove_file(&atm).unwrap();
    let failed = start();
    assert_eq!(failed["state"], "restarting", "{failed}");
    assert!(
        failed["last_line"]
            .as_str()
            .is_some_and(|line| line.contains(&format!("missing binary {}", atm.display()))),
        "{failed}"
    );
    assert!(!d.record("relay").exists());
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn boxed_voice_bridge_is_sealed_can_relay_its_files_and_drains_on_stop() {
    let d = Desk::new();
    let home = d.0.user_home();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    let folder = home.join("phone");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("fixture.txt"), "channel payload\n").unwrap();
    fs::write(folder.join("photo.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    let ssh = home.join(".ssh/private.png");
    fs::create_dir(ssh.parent().unwrap()).unwrap();
    fs::write(&ssh, b"\x89PNG\r\n\x1a\n").unwrap();
    let seat = d.0.paths.root.join("seats/reader/notes/private.txt");
    fs::create_dir_all(seat.parent().unwrap()).unwrap();
    fs::write(&seat, "seat secret\n").unwrap();
    // Also keep a seat's working files outside the fake home and state.
    let work = d.0.dir.path();
    let outside = work.join("outside.txt");
    fs::write(&outside, "outside payload\n").unwrap();
    let neighbour = bin.join("neighbour");
    fs::write(&neighbour, "not part of either executable\n").unwrap();
    std::os::unix::fs::symlink(&outside, folder.join("link.txt")).unwrap();

    let preflight = r#"#!/usr/bin/python3
import os, shutil, signal, subprocess, sys
from pathlib import Path
folder, ssh, seat, outside, neighbour = map(Path, sys.argv[5:])
assert Path.cwd() == folder == Path.home()
assert Path('fixture.txt').read_text() == 'channel payload\n'
Path('wrote.txt').write_text('box write\n')
Path('/tmp/channel-scratch').write_text('private scratch\n')
for private in (ssh, seat, outside, neighbour):
    assert not private.exists(), private
assert sys.stdin.read() == ''
assert not os.environ.get('FAKE_ATM')
root = Path(os.environ['ATM_CORE_HOME'])
assert {p.name for p in root.iterdir()} == {'config.toml', 'run'}
assert {p.name for p in (root / 'run').iterdir()} == {'atmd.sock'}
socket = root / 'run/atmd.sock'
assert Path(os.environ['ATM_SOCKET']) == socket and socket.is_socket()
assert not os.access(root, os.W_OK) and not os.access(socket.parent, os.W_OK)
config = (root / 'config.toml').read_text()
assert '[transcribe]' in config and '[speak]' in config
assert not os.access(root / 'config.toml', os.W_OK)
assert not os.access(sys.argv[0], os.W_OK)
atm = shutil.which('atm')
assert atm and not os.access(atm, os.W_OK)
assert all(not Path('/proc/self/fd', fd).exists()
           for fd in os.listdir('/proc/self/fd') if int(fd) > 2)
for net_file in ('resolv.conf', 'hosts', 'nsswitch.conf'):
    assert Path('/etc', net_file).is_file()
assert subprocess.check_output(['curl', '--fail', '--silent', '--show-error',
                                '--ipv4', '--noproxy', '*', '--max-time', '30', sys.argv[4]]) == b'channel-ok'
# Park a separate session so the test can check what the keeper drains.
r, w = os.pipe()
if os.fork() == 0:
    os.close(r)
    os.setsid()
    os.write(w, b'y')
    os.close(w)
    while True:
        signal.pause()
os.close(w)
assert os.read(r, 1) == b'y'
os.close(r)
sys.argv = sys.argv[:4]
"#;
    let script = bin.join("bridge");
    support::write_executable(
        &script,
        format!("{preflight}{TRY_SCRIPT}").as_bytes(),
        0o700,
    );
    let commands = [
        ("me", vec!["me"]),
        (
            "file",
            vec!["send", "--attach-file", "wrote.txt", "reader", "boxed file"],
        ),
        (
            "picture",
            vec!["send", "--attach", "photo.png", "reader", "boxed picture"],
        ),
        (
            "outside",
            vec![
                "send",
                "--attach-file",
                outside.to_str().unwrap(),
                "reader",
                "outside",
            ],
        ),
        (
            "outside picture",
            vec![
                "send",
                "--attach",
                ssh.to_str().unwrap(),
                "reader",
                "outside picture",
            ],
        ),
        (
            "link",
            vec!["send", "--attach-file", "link.txt", "reader", "link"],
        ),
        (
            "parent",
            vec![
                "send",
                "--attach",
                "../phone/fixture.txt",
                "reader",
                "parent",
            ],
        ),
    ];
    let config = d.0.paths.config();
    let settings = "[transcribe]\n[speak]\n";
    fs::write(&config, settings).unwrap();
    let path = std::env::join_paths([&work.join("bin"), Path::new("/usr/bin")]).unwrap();
    let mut daemon =
        d.0.atmd_with(&[("ATM_CORE_BWRAP", "/usr/bin/bwrap")], |cmd| {
            cmd.env("PATH", path);
        });
    d.0.call("start", json!({"id": "reader", "dir": work}))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "http://localhost:{}/channel",
        listener.local_addr().unwrap().port()
    );
    let encoded = json!(commands).to_string();
    let args = [
        "atm",
        "boxed",
        &encoded,
        &url,
        folder.to_str().unwrap(),
        ssh.to_str().unwrap(),
        seat.to_str().unwrap(),
        outside.to_str().unwrap(),
        neighbour.to_str().unwrap(),
    ];
    fs::write(&config, format!("{settings}[[channel]]\nname = 'relay'\nscope = 'speaks-for-owner'\nbox = true\nfolder = {}\ncommand = {}\nargs = {}\n", json!(folder), json!(script), json!(args))).unwrap();
    d.atm(&["channel", "start", "relay"]);
    let progress = || {
        let log = d.log("relay");
        assert!(
            !log.contains("Traceback") && !log.contains("bwrap:"),
            "{log}"
        );
        log
    };
    let mut stream = None;
    until(
        "boxed curl connects over loopback",
        Duration::from_secs(30),
        || {
            progress();
            match listener.accept() {
                Ok((accepted, _)) => stream = Some(accepted),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => panic!("accept fixture connection: {e}"),
            }
            stream.is_some()
        },
    );
    let stream = stream.unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut http = BufReader::new(stream);
    let mut line = String::new();
    http.read_line(&mut line).unwrap();
    assert_eq!(line, "GET /channel HTTP/1.1\r\n");
    loop {
        line.clear();
        assert_ne!(
            http.read_line(&mut line).unwrap(),
            0,
            "incomplete HTTP request"
        );
        if line == "\r\n" {
            break;
        }
    }
    http.get_mut()
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nchannel-ok")
        .unwrap();
    drop(http);
    drop(listener);
    until("boxed bridge is ready", Duration::from_secs(30), || {
        progress().contains("ready boxed\n")
    });
    let tried = |label| d.tried("relay", "boxed", label);
    assert!(tried("me").starts_with("0: channel relay, speaking for @"));
    for label in ["file", "picture"] {
        assert!(
            tried(label).ends_with(" sent to reader"),
            "{}",
            tried(label)
        );
    }
    for label in ["outside", "outside picture", "link", "parent"] {
        assert_eq!(
            tried(label),
            "1: atm: a boxed channel can only attach regular files inside its folder without links"
        );
    }
    let relayed: Vec<Message> = fs::read_to_string(d.0.paths.log())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Message>(line).unwrap())
        .filter(|m| {
            m.via_channel
                .as_ref()
                .is_some_and(|id| id.as_str() == "relay")
        })
        .collect();
    let [file, photo] = relayed.as_slice() else {
        panic!("expected two messages: {relayed:?}")
    };
    assert_eq!(file.files[0].name, "wrote.txt");
    assert_eq!(
        fs::read_to_string(
            d.0.paths
                .message_images()
                .join(format!("files-{}/1/wrote.txt", file.id))
        )
        .unwrap(),
        "box write\n"
    );
    assert_eq!(photo.images.len(), 1);
    assert_eq!(
        fs::read_to_string(folder.join("wrote.txt")).unwrap(),
        "box write\n"
    );

    fn hold_tree(pid: u32, held: &mut Vec<Held>) {
        held.push(Held::open_pid(pid).unwrap().unwrap());
        let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
        for child in children.split_ascii_whitespace() {
            hold_tree(child.parse().unwrap(), held);
        }
    }
    let mut held = Vec::new();
    hold_tree(d.pid("relay").pid, &mut held);
    assert!(held.len() >= 4, "expected keeper, bwrap, bridge and child");
    d.atm(&["channel", "stop", "relay"]);
    assert!(!d.record("relay").exists());
    for p in held {
        assert!(
            p.exited(Duration::ZERO).unwrap(),
            "still running: {:?}",
            p.id()
        );
    }
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn owner_voice_follows_the_pinned_owner_and_guest_threads_separately() {
    let d = Desk::new();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut daemon = d.0.atmd(&[]);
    d.0.call("start", json!({"id": "reader", "dir": d.0.dir.path()}))
        .unwrap();
    for person in ["ada", "bob"] {
        d.atm(&["person", "add", person, "--reach", "reader"]);
    }
    d.atm(&["send", "--wait", "reader", "say owner-ready"]);
    d.atm(&[
        "send",
        "--wait",
        "--as",
        "@ada",
        "reader",
        "say guest-ready",
    ]);
    let followed = |channel: &str| {
        d.log(channel)
            .lines()
            .filter_map(|line| line.strip_prefix("follow line -> ").map(str::to_owned))
            .collect::<Vec<_>>()
    };
    for (channel, thread, person, ready) in [
        ("own", vec!["reader"], owner.as_str(), "owner-ready"),
        ("guest", vec!["@ada", "reader"], "@ada", "guest-ready"),
    ] {
        let args = [
            &["history", "--follow", "--json", "--last", "50", "--"][..],
            &thread,
        ]
        .concat();
        // Exercise a scope with no people line as well as a scope with listed guests.
        let people: &[&str] = &["ada"];
        d.voice(
            channel,
            (channel == "guest").then_some(people),
            "follow",
            &[("follow", args)],
        );
        d.atm(&["channel", "start", channel]);
        until("follower's initial thread", Duration::from_secs(30), || {
            followed(channel)
                .iter()
                .any(|line| line == &format!("reader>{person}:{ready}"))
        });
    }
    d.atm(&["send", "--wait", "--as", "@bob", "reader", "say unrelated"]);
    d.atm(&["send", "--wait", "--as", "@ada", "reader", "say guest-next"]);
    d.atm(&["send", "--wait", "reader", "say owner-next"]);
    for (channel, person, prefix) in [("own", owner.as_str(), "owner"), ("guest", "@ada", "guest")]
    {
        until(
            "live follower received the answer",
            Duration::from_secs(30),
            || {
                followed(channel)
                    .iter()
                    .any(|line| line == &format!("reader>{person}:{prefix}-next"))
            },
        );
        assert_eq!(
            followed(channel),
            [
                format!("{person}>reader:say {prefix}-ready"),
                format!("reader>{person}:{prefix}-ready"),
                format!("{person}>reader:say {prefix}-next"),
                format!("reader>{person}:{prefix}-next"),
            ]
        );
    }
    shutdown(&mut daemon, Duration::from_secs(30));
}

/// The first word `atm send` printed: the new message's id.
fn sent(output: &str) -> String {
    output.split_whitespace().next().unwrap().to_owned()
}

/// The stored messages, each as `from>to:body`.
fn stored(d: &Desk) -> Vec<String> {
    fs::read_to_string(d.0.paths.log())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Message>(line).unwrap())
        .map(|m| format!("{}>{}:{}", m.from, m.to, m.body))
        .collect()
}

#[test]
fn a_scoped_channel_sends_as_its_people_and_reads_only_their_conversations() {
    let d = Desk::new();
    // What a schedule fired, stored before the daemon starts: one the seat set for ada, with what its check
    // printed, and one ada set for another agent. Neither is a message she sent or received.
    let fired = |from: &str, for_: &str, body: &str| {
        let check = FiringCheck {
            command: "check-the-books".into(),
            result: CheckResult {
                exit: CheckExit::Exited { code: 1 },
                stdout: "a private finding".into(),
                stderr: String::new(),
                cut: false,
            },
        };
        let draft = Draft {
            firing: Some(Firing {
                schedule: "s1".parse().unwrap(),
                for_: for_.parse().unwrap(),
                due: 7,
                attempt: 1,
                check: Some(check),
            }),
            sent_at: None,
            from: from.parse().unwrap(),
            to: "reader".parse().unwrap(),
            body: body.into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        };
        let store = Store::open(&d.0.paths.root).unwrap();
        store.append(draft).unwrap().id.to_string()
    };
    let fired_for_ada = fired("reader", "@ada", "the setter's instructions");
    let fired_by_ada = fired("@ada", "other", "set by ada for another");
    let mut daemon = d.0.atmd(&[]);
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    for agent in ["reader", "other"] {
        d.0.call("start", json!({"id": agent, "dir": d.0.dir.path()}))
            .unwrap();
    }
    for person in ["ada", "bob"] {
        d.atm(&["person", "add", person, "--reach", "reader"]);
    }
    // One finished conversation each for the owner, for a person of another channel, and for the channel's own.
    let of_owner = sent(&d.atm(&["send", "--wait", "reader", "say to-owner"]));
    let of_bob = sent(&d.atm(&["send", "--as", "@bob", "--wait", "reader", "say to-bob"]));
    let of_ada = sent(&d.atm(&["send", "--as", "@ada", "--wait", "reader", "say to-ada"]));
    let before = stored(&d);

    let as_ada = |rest: &[&'static str]| [&["send", "--as", "@ada"], rest].concat();
    fn reply(id: &str) -> Vec<&str> {
        vec!["send", "--as", "@ada", "--reply-to", id, "no"]
    }
    let commands: Vec<(&str, Vec<&str>)> = vec![
        ("me", vec!["me"]),
        ("read all", vec!["history", "--json"]),
        (
            "read after",
            vec!["history", "--json", "--after", &of_owner],
        ),
        ("read reader", vec!["history", "--json", "--", "reader"]),
        (
            "read ada",
            vec!["history", "--json", "--", "@ada", "reader"],
        ),
        (
            "read bob",
            vec!["history", "--json", "--", "@bob", "reader"],
        ),
        ("read bob alone", vec!["history", "--json", "--", "@bob"]),
        (
            "read owner",
            vec!["history", "--json", "--", &owner, "reader"],
        ),
        ("read other", vec!["history", "--json", "--", "other"]),
        // Refused sends first, so that nothing below changes what was stored before the good ones.
        ("send none", vec!["send", "reader", "no"]),
        ("send bob", vec!["send", "--as", "@bob", "reader", "no"]),
        ("send owner", vec!["send", "--as", &owner, "reader", "no"]),
        ("send carol", vec!["send", "--as", "@carol", "reader", "no"]),
        ("send eve", vec!["send", "--as", "@eve", "reader", "no"]),
        ("send agent", vec!["send", "--as", "other", "reader", "no"]),
        ("send reach", as_ada(&["other", "no"])),
        (
            "send blocker",
            as_ada(&["--blocker", "--no-wait", "reader", "no"]),
        ),
        ("send wait", as_ada(&["--wait", "reader", "no"])),
        ("reply bob", reply(&of_bob)),
        ("reply owner", reply(&of_owner)),
        ("reply missing", reply("m999")),
        ("reply fired for", reply(&fired_for_ada)),
        ("reply fired by", reply(&fired_by_ada)),
        (
            "send ada",
            as_ada(&["--sent-at", "5", "reader", "say from-bridge"]),
        ),
        (
            "reply ada",
            vec![
                "send",
                "--as",
                "@ada",
                "--reply-to",
                &of_ada,
                "say follow-up",
            ],
        ),
    ];
    // carol is on the line but the owner never listed her; eve is neither.
    d.trying("scoped", Some(&["ada", "carol"]), "bridge", &commands);
    d.atm(&["channel", "start", "scoped"]);
    d.ready("scoped", "bridge");
    let ended = |label: &str| d.tried("scoped", "bridge", label);

    // carol is on its line, but not a listed person: it cannot speak as her, and `me` does not say it can.
    assert_eq!(ended("me"), "0: channel scoped, speaking as @ada");
    let hers = r#"0: ["@ada>reader:say to-ada", "reader>@ada:to-ada"]"#;
    for label in ["read all", "read after", "read reader", "read ada"] {
        assert_eq!(ended(label), hers, "{label}");
    }
    for label in ["read bob", "read bob alone", "read owner", "read other"] {
        assert_eq!(ended(label), "0: []", "{label}");
    }

    assert!(ended("send none").contains("may not use 'send': it sends only with --as"));
    for label in [
        "send bob",
        "send owner",
        "send carol",
        "send eve",
        "send agent",
    ] {
        let ended = ended(label);
        assert!(
            ended.starts_with("1: atm: channel 'scoped' may not speak as "),
            "{label}: {ended}"
        );
    }
    assert_eq!(ended("send reach"), "1: atm: @ada may not reach other");
    for label in ["send blocker", "send wait"] {
        let ended = ended(label);
        assert!(
            ended.contains("sends plain messages only"),
            "{label}: {ended}"
        );
    }
    for (label, id) in [
        ("reply bob", of_bob.as_str()),
        ("reply owner", of_owner.as_str()),
        ("reply missing", "m999"),
        ("reply fired for", fired_for_ada.as_str()),
        ("reply fired by", fired_by_ada.as_str()),
    ] {
        assert_eq!(
            ended(label),
            format!("1: atm: {id} is not a message to or from @ada")
        );
    }
    assert!(ended("send ada").ends_with(" sent to reader"));
    assert!(ended("reply ada").ends_with(" sent to reader"));

    // Only the two good sends were stored, both from her. The agent's answers may still be on their way.
    let added: Vec<String> = stored(&d)
        .into_iter()
        .skip(before.len())
        .filter(|line| !line.starts_with("reader>"))
        .collect();
    assert_eq!(
        added,
        ["@ada>reader:say from-bridge", "@ada>reader:say follow-up"]
    );
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn a_scoped_channel_follows_only_its_people_and_only_while_they_are_listed() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[]);
    d.0.call("start", json!({"id": "reader", "dir": d.0.dir.path()}))
        .unwrap();
    for person in ["ada", "bob", "dora"] {
        d.atm(&["person", "add", person, "--reach", "reader"]);
    }
    let start = sent(&d.atm(&["send", "--wait", "reader", "say start"]));
    let follow = ["history", "--follow", "--json", "--after", &start];
    d.trying(
        "scoped",
        Some(&["ada", "dora"]),
        "follow",
        &[("follow", follow)],
    );
    d.atm(&["channel", "start", "scoped"]);
    let followed = || -> Vec<String> {
        d.log("scoped")
            .lines()
            .filter_map(|line| line.strip_prefix("follow line -> "))
            .map(str::to_owned)
            .collect()
    };

    d.atm(&["send", "--wait", "reader", "say to-owner"]);
    d.atm(&["send", "--as", "@bob", "--wait", "reader", "say to-bob"]);
    d.atm(&["send", "--as", "@ada", "--wait", "reader", "say to-ada"]);
    until("ada's lines", Duration::from_secs(30), || {
        followed().len() >= 2
    });
    assert_eq!(followed(), ["@ada>reader:say to-ada", "reader>@ada:to-ada"]);

    // Her message is taken while she is listed and answered after the owner removed her. The answer is stored,
    // but the channel is no longer shown it: the list is asked for every message, not once at the start.
    let gate = d.0.dir.path().join("held");
    d.atm(&["send", "--as", "@ada", "reader", "gate held ; say late"]);
    until("the agent's turn", Duration::from_secs(30), || {
        gate.with_extension("entered").exists()
    });
    until("the held message", Duration::from_secs(30), || {
        followed().len() >= 3
    });
    d.atm(&["person", "remove", "ada"]);
    fs::write(gate.with_extension("release"), "").unwrap();
    d.atm(&["send", "--as", "@dora", "--wait", "reader", "say to-dora"]);
    until("dora's lines", Duration::from_secs(30), || {
        followed().iter().any(|line| line == "reader>@dora:to-dora")
    });
    assert!(stored(&d).iter().any(|line| line == "reader>@ada:late"));
    assert_eq!(
        followed(),
        [
            "@ada>reader:say to-ada",
            "reader>@ada:to-ada",
            "@ada>reader:gate held ; say late",
            "@dora>reader:say to-dora",
            "reader>@dora:to-dora"
        ]
    );
    shutdown(&mut daemon, Duration::from_secs(30));
}

/// The example connector of the channel guide, run as the guide says: a scoped channel for one person.
#[test]
fn the_example_echo_connector_answers_as_its_person_and_picks_up_where_it_stopped() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[]);
    d.0.call("start", json!({"id": "helper", "dir": d.0.dir.path()}))
        .unwrap();
    d.atm(&["person", "add", "ada", "--reach", "helper"]);
    // Its place is set before it first runs, as after an earlier run: it then reads on from there.
    let cursor = d.0.dir.path().join("echo.cursor");
    let start = sent(&d.atm(&["send", "--wait", "helper", "say start"]));
    fs::write(&cursor, start).unwrap();
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/crates/channels/echo/echo.py");
    let atm = atm_exe();
    let args = [
        example,
        "ada",
        cursor.to_str().unwrap(),
        atm.to_str().unwrap(),
    ];
    d.python("echo", Some(&["ada"]), &args.map(str::to_owned));
    d.atm(&["channel", "start", "echo"]);
    let count = |line: &str| stored(&d).iter().filter(|stored| *stored == line).count();

    // The agent writes to her. The connector sends it back as her, and the agent answers that.
    d.atm(&[
        "send",
        "--wait",
        "helper",
        r#"run "$ATM" send @ada ping ; say done"#,
    ]);
    until("the answer to the echo", Duration::from_secs(30), || {
        count("helper>@ada:echo: echo: ping") == 1
    });
    assert_eq!(count("helper>@ada:ping"), 1);
    assert_eq!(count("@ada>helper:echo: ping"), 1);
    // The echo follows up the agent's message, and the agent's answer is not echoed again.
    let messages: Vec<Message> = fs::read_to_string(d.0.paths.log())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ping = messages.iter().find(|m| m.body == "ping").unwrap();
    let echo = messages.iter().find(|m| m.body == "echo: ping").unwrap();
    assert_eq!(echo.reply_to, Some(ping.id));
    assert_eq!(echo.from, Address::Person("ada".into()));

    // While it is stopped the agent writes again. Started again, it echoes that and nothing a second time.
    d.atm(&["channel", "stop", "echo"]);
    d.atm(&[
        "send",
        "--wait",
        "helper",
        r#"run "$ATM" send @ada pong ; say done"#,
    ]);
    assert_eq!(count("@ada>helper:echo: pong"), 0);
    d.atm(&["channel", "start", "echo"]);
    until("the second answer", Duration::from_secs(30), || {
        count("helper>@ada:echo: echo: pong") == 1
    });
    assert_eq!(count("@ada>helper:echo: pong"), 1);
    assert_eq!(count("@ada>helper:echo: ping"), 1);
    assert!(
        !d.log("echo").contains("could not echo"),
        "{}",
        d.log("echo")
    );
    shutdown(&mut daemon, Duration::from_secs(30));
}

/// Stands in for `atm` below the example: logs how it was called, gives one message for `history`, and for
/// `send` is killed with the example (if a `.crash` file is beside it) or prints nothing.
const STAND_IN_ATM: &str = r#"#!/bin/sh
echo "$*" >> "$0.calls"
case "$1" in
history)
    echo '{"v":1,"id":"m7","from":"helper","to":"@ada","body":"ping","notice":false,"final_text":false}'
    ;;
send)
    if [ -e "$0.crash" ]; then kill -KILL "$PPID" $$; fi
    ;;
esac
"#;

#[test]
fn the_example_saves_its_place_first_so_a_crash_or_a_failed_send_repeats_nothing() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    support::write_executable(&at("atm"), STAND_IN_ATM.as_bytes(), 0o755);
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/crates/channels/echo/echo.py");
    let run = || {
        std::process::Command::new("/usr/bin/python3")
            .args([example, "ada"])
            .args([at("cursor"), at("atm")])
            .output()
            .unwrap()
    };
    let calls = || fs::read_to_string(at("atm.calls")).unwrap();

    // An empty place file is no place: it starts at the newest message. It is killed in the middle of the
    // send, and has saved its place by then.
    fs::write(at("cursor"), "").unwrap();
    fs::write(at("atm.crash"), "").unwrap();
    let killed = run();
    assert_eq!(killed.status.signal(), Some(libc::SIGKILL));
    assert_eq!(
        calls(),
        "history --follow --json --last 0\nsend --as @ada --reply-to m7\n"
    );
    assert_eq!(fs::read_to_string(at("cursor")).unwrap(), "m7");
    assert!(!at("cursor.new").exists());

    // Started again it reads on after that message. A send that prints no id is reported, not a crash.
    fs::remove_file(at("atm.crash")).unwrap();
    fs::remove_file(at("atm.calls")).unwrap();
    let ended = run();
    assert!(calls().starts_with("history --follow --json --after m7\n"));
    let said = String::from_utf8_lossy(&ended.stdout);
    assert_eq!(said, "could not echo m7: atm send printed no id\n");
    assert_eq!(ended.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&ended.stderr),
        "echo: atm history ended\n"
    );
}

#[test]
fn what_a_killed_keeper_leaves_is_ended_and_is_never_the_owner() {
    let d = Desk::new();
    let mut daemon = d.0.atmd(&[]);
    d.trying("scoped", Some(&["ada"]), "loop", &[("me", ["me"])]);
    d.atm(&["channel", "start", "scoped"]);
    let keeper = d.pid("scoped");
    let mut left = Vec::new();
    until("the bridge and its child", Duration::from_secs(30), || {
        left = process_lines(&d.log("scoped")).map(|(_, id)| id).collect();
        left.len() == 2
    });

    // As the kernel does when memory runs out: no TERM, and nothing the keeper could do about it.
    Held::open(keeper)
        .unwrap()
        .unwrap()
        .signal(libc::SIGKILL)
        .unwrap();
    until("what the keeper left", Duration::from_secs(30), || {
        !left.iter().any(|&id| alive(id))
    });
    until("a new keeper", Duration::from_secs(30), || {
        d.load(&d.record("scoped"))
            .is_some_and(|record| record.process != keeper)
    });
    d.atm(&["channel", "stop", "scoped"]);
    assert!(!d.log("scoped").contains("escaped"), "{}", d.log("scoped"));
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn a_keeper_this_daemon_does_not_know_is_refused() {
    let d = Desk::new();
    let _daemon = d.0.atmd(&[]);
    // A keeper as another daemon, or this one before a crash, would have started it: nothing here lists it.
    let stray = std::process::Command::new(env!("CARGO_BIN_EXE_atmd"))
        .arg("--channel-child")
        .args([atm_exe().to_str().unwrap(), "me"])
        .env("ATM_CORE_HOME", &d.0.paths.root)
        .env_remove("ATM_SOCKET")
        .env_remove("ATM_AGENT")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&stray.stderr),
        "atm: cannot tell who is calling\n"
    );
    assert_eq!(String::from_utf8_lossy(&stray.stdout), "");
    // The same command with no keeper above it is the owner.
    assert!(d.0.atm(&["me"]).status.success());
}

#[test]
fn shutdown_terms_all_channels_then_kills_the_one_that_ignores_it() {
    let d = Desk::new();
    let handles = d.script_args("handle", "graceful");
    let ignores = d.script_args("stubborn", "stubborn");
    // The alphabetically first bridge is the slow one: it must not delay sending TERM to the second.
    d.setup(&[
        ("alpha", "/usr/bin/python3", &refs(&ignores)),
        ("beta", "/usr/bin/python3", &refs(&handles)),
    ]);
    let mut daemon = d.0.atmd(&[]);
    d.ready("alpha", "stubborn");
    d.ready("beta", "graceful");
    let slow = d.pid("alpha");
    let [bridge, same, group, escaped] = d.tree("alpha");
    assert_eq!(stat(slow.pid).unwrap().sid, slow.pid);
    for id in [bridge, same, group] {
        assert_eq!(stat(id.pid).unwrap().sid, slow.pid);
    }
    assert_eq!(stat(escaped.pid).unwrap().sid, escaped.pid);
    let fast = d.pid("beta");
    let started = Instant::now();
    Held::open_pid(daemon.child.id())
        .unwrap()
        .unwrap()
        .signal(libc::SIGTERM)
        .unwrap();
    until("TERM delivered to beta", Duration::from_secs(3), || {
        d.log("beta").contains("TERM graceful\n")
    });
    for term in ["stubborn", "same", "group"] {
        until(term, Duration::from_secs(3), || {
            d.log("alpha").contains(&format!("TERM {term}\n"))
        });
    }
    assert!(alive(slow));
    assert!(alive(escaped));
    until("alpha killed", Duration::from_secs(12), || !alive(slow));
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!([fast, bridge, same, group, escaped]
        .into_iter()
        .all(|id| !alive(id)));
    assert!(daemon.child.wait().unwrap().success());
    assert!(!d.record("alpha").exists());
    assert!(!d.record("beta").exists());
}

#[test]
fn crash_recovery_stops_old_process_before_starting_its_replacement() {
    let d = Desk::new();
    let previous = d.script_args("tree", "old");
    let removed = d.script_args("handle", "removed");
    d.setup(&[
        ("relay", "/usr/bin/python3", &refs(&previous)),
        ("discard", "/usr/bin/python3", &refs(&removed)),
    ]);
    let mut daemon = d.0.atmd(&[]);
    d.ready("relay", "old");
    d.ready("discard", "removed");
    let old = d.pid("relay");
    let previous_tree = d.tree("relay");
    let removed = d.pid("discard");
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    assert!(alive(old));
    assert!(previous_tree.into_iter().all(alive));
    assert!(alive(removed));

    d.script("relay", "handle", "new");
    // Model a pid that has been reused: the daemon must leave it alone despite the current boot id.
    let current = ProcId::of(std::process::id()).unwrap();
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    fs::write(
        d.record("unrelated"),
        json!({"boot": boot.trim(), "process": {"pid": current.pid, "start": current.start + 1}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        d.record("rebooted"),
        json!({"boot": "previous-boot", "process": current}).to_string(),
    )
    .unwrap();
    let mut daemon = d.0.atmd(&[]);
    d.ready("relay", "new");
    let relay = d.log("relay");
    let before_start = relay.split_once("ready new\n").unwrap().0;
    for label in ["old", "same", "group", "session"] {
        assert!(before_start.contains(&format!("TERM {label}\n")), "{relay}");
    }
    assert!(!alive(old));
    assert!(previous_tree.into_iter().all(|id| !alive(id)));
    assert!(!alive(removed));
    assert!(!d.record("unrelated").exists());
    assert!(!d.record("rebooted").exists());
    assert!(!d.record("discard").exists());
    shutdown(&mut daemon, Duration::from_secs(3));
}

#[test]
fn bridge_exit_drains_its_children_before_restart() {
    let d = Desk::new();
    d.script("relay", "tree", "restart");
    let mut daemon = d.0.atmd(&[]);
    let old_keeper = d.pid("relay");
    let tree = d.tree("relay");
    Held::open(tree[0])
        .unwrap()
        .unwrap()
        .signal(libc::SIGKILL)
        .unwrap();
    until("replacement bridge", Duration::from_secs(5), || {
        d.load(&d.record("relay"))
            .is_some_and(|r| r.process != old_keeper)
    });
    assert!(!alive(old_keeper));
    assert!(tree.into_iter().all(|id| !alive(id)));
    // Let the replacement finish starting its children: a TERM mid-start can leave one atmd never saw.
    until("replacement ready", Duration::from_secs(5), || {
        d.log("relay").matches("ready restart\n").count() >= 2
    });
    shutdown(&mut daemon, Duration::from_secs(3));
}

#[test]
fn config_rejects_bad_names_commands_and_duplicates_without_breaking_daemon() {
    let d = Desk::new();
    let _daemon = d.0.atmd(&[]);
    for (config, expected) in [
        (vec![("../bad", "/bin/true", &[][..])], "invalid id"),
        (
            vec![("relay", "relative", &[][..])],
            "command must be absolute",
        ),
        (
            vec![("relay", "/bin/true", &[][..]); 2],
            "duplicate channel 'relay'",
        ),
    ] {
        d.setup(&config);
        let output = d.0.atm(&["channel", "start", "relay"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
        assert!(d.atm(&["channel", "list"]).is_empty());
    }
}

#[test]
fn unavailable_box_folder_does_not_block_other_channels() {
    let d = Desk::new();
    d.script("healthy", "handle", "healthy");
    let folder = d.0.user_home().join("phone");
    let config = d.0.paths.root.join("channels.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}[[channel]]\nname = 'relay'\ncommand = '/bin/true'\npeople = []\nbox = true\nfolder = {}\n", json!(folder))).unwrap();
    let atm = atm_exe();
    let path = std::env::join_paths([atm.parent().unwrap(), Path::new("/usr/bin")]).unwrap();
    let mut daemon = d.0.atmd_with(&[], |cmd| {
        cmd.env("PATH", path);
    });
    // The good bridge starts at daemon startup, and its explicit start rereads the same config.
    until(
        "healthy bridge starts even with missing boxed storage",
        Duration::from_secs(30),
        || {
            d.log("healthy").contains("ready healthy\n")
                && d.log("relay").contains("missing folder")
        },
    );
    let old = d.pid("healthy");
    d.atm(&["channel", "stop", "healthy"]);
    assert!(!alive(old));
    d.atm(&["channel", "start", "healthy"]);
    assert_ne!(old, d.pid("healthy"));
    assert!(!d.record("relay").exists());

    // A symlink or non-directory in place of the absent folder is also refused at launch.
    d.atm(&["channel", "stop", "relay"]);
    std::os::unix::fs::symlink(d.0.dir.path(), &folder).unwrap();
    d.atm(&["channel", "start", "relay"]);
    assert!(d
        .log("relay")
        .contains("channel folder must not contain symlinks"));
    assert!(!d.record("relay").exists());
    d.atm(&["channel", "stop", "relay"]);
    fs::remove_file(&folder).unwrap();
    fs::write(&folder, "not a directory").unwrap();
    d.atm(&["channel", "start", "relay"]);
    assert!(d
        .log("relay")
        .contains("unexpected type or permissions for a channel mount"));
    assert!(!d.record("relay").exists());
    shutdown(&mut daemon, Duration::from_secs(30));
}

#[test]
fn xdg_config_replaces_state_fallback_but_not_channels_toml() {
    // This tests config, not shutdown latency. Wait for exit while the keepers drain their
    // bridges (which can include the TERM grace and /proc sweeps); only bound a real hang.
    const WATCHDOG: Duration = Duration::from_mins(2);
    let mut d = Desk::new();
    let home = d.0.user_home();
    let xdg = home.join("xdg");
    let config = xdg.join("atm-core/config.toml");
    d.0.paths = Paths::resolve(
        None,
        Some(home.into_os_string()),
        Some(xdg.clone().into_os_string()),
    );
    let env = [
        ("ATM_CORE_HOME", ""),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
    ];
    let state_config = d.0.paths.root.join("config.toml");
    let from_state = d.script_args("handle", "from state config");
    Desk::write_config(
        &state_config,
        &[("old", "/usr/bin/python3", &refs(&from_state))],
    );
    d.script("legacy", "handle", "from channels.toml");

    let mut daemon = d.0.atmd(&env);
    d.ready("old", "from state config");
    d.ready("legacy", "from channels.toml");
    assert_eq!(d.0.paths.config(), state_config);

    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "invalid TOML").unwrap();
    let output = d.0.atm(&["channel", "start", "old"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(config.to_str().unwrap()));
    let from_xdg = d.script_args("handle", "from XDG config");
    Desk::write_config(&config, &[("new", "/usr/bin/python3", &refs(&from_xdg))]);
    assert_eq!(d.0.paths.config(), config);
    let output = d.0.atm(&["channel", "start", "old"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(config.to_str().unwrap()));
    d.atm(&["channel", "start", "new"]);
    d.ready("new", "from XDG config");
    shutdown(&mut daemon, WATCHDOG);
    assert_eq!(
        daemon.stderr(),
        format!(
            "atmd: move {} to {}\n",
            state_config.display(),
            config.display()
        )
    );

    let mut daemon = d.0.atmd(&env);
    until(
        "only XDG and channels.toml channels, both ready",
        WATCHDOG,
        || {
            // The list can say running before the replacement bridges have started. Logs append.
            d.log("legacy")
                .matches("ready from channels.toml\n")
                .count()
                >= 2
                && d.log("new").matches("ready from XDG config\n").count() >= 2
                && d.atm(&["channel", "list"]) == "legacy: running\nnew: running\n"
        },
    );
    shutdown(&mut daemon, WATCHDOG);
    assert!(daemon.stderr().is_empty());
}

#[test]
fn a_default_daemon_does_not_set_an_override_for_its_channel() {
    let mut d = Desk::new();
    let home = d.0.user_home();
    let config = home.join(".config/atm-core/config.toml");
    d.0.paths = Paths::resolve(None, Some(home.into_os_string()), None);
    let args = d.script_args("default", "default state");
    Desk::write_config(&config, &[("relay", "/usr/bin/python3", &refs(&args))]);
    let mut daemon = d.0.atmd(&[
        ("ATM_CORE_HOME", ""),
        ("XDG_CONFIG_HOME", ""),
        ("ATM_EXTRA", "strip"),
        ("BRIDGE_TEST_ENV", "keep"),
    ]);
    d.ready("relay", "default state");
    shutdown(&mut daemon, Duration::from_secs(3));
}

#[test]
fn the_daemon_passes_an_absolute_override_even_if_started_with_a_relative_one() {
    let d = Desk::new();
    let xdg = d.0.user_home().join("xdg");
    let xdg_config = xdg.join("atm-core/config.toml");
    fs::create_dir_all(xdg_config.parent().unwrap()).unwrap();
    fs::write(&xdg_config, "invalid TOML").unwrap();
    let args = d.script_args("override", "relative state");
    Desk::write_config(
        &d.0.paths.root.join("config.toml"),
        &[("relay", "/usr/bin/python3", &refs(&args))],
    );
    let cwd = std::env::current_dir().unwrap();
    let mut relative: PathBuf = cwd
        .strip_prefix("/")
        .unwrap()
        .components()
        .map(|_| "..")
        .collect();
    relative.push(d.0.paths.root.strip_prefix("/").unwrap());
    let mut daemon = d.0.atmd(&[
        ("ATM_CORE_HOME", relative.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("BRIDGE_TEST_ENV", "keep"),
    ]);
    d.ready("relay", "relative state");
    shutdown(&mut daemon, Duration::from_secs(3));
}

//! Private daemons running stand-in bridges (no accounts, real harnesses or live ATM).

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_core::{address::Address, message::Message, paths::Paths, procid::ProcId};
use atmd::procid::{stat, Held, ProcIdExt};
use serde::Deserialize;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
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
    let mut status: Option<ExitStatus> = None;
    until("daemon shutdown", timeout, || {
        status = daemon.child.try_wait().unwrap();
        status.is_some()
    });
    assert!(status.unwrap().success(), "{}", daemon.stderr());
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
fn xdg_config_replaces_state_fallback_but_not_channels_toml() {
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
    shutdown(&mut daemon, Duration::from_secs(3));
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
        "only XDG and channels.toml channels",
        Duration::from_secs(5),
        || d.atm(&["channel", "list"]) == "legacy: running\nnew: running\n",
    );
    shutdown(&mut daemon, Duration::from_secs(3));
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

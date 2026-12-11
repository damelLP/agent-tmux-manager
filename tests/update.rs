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
use atmd::update::Layout;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use support::{Atmd, Sandbox};

const ID: &str = "0123456789abcdef0123456789abcdef01234567";

/// Says what it was asked, and answers the main pid question from a file the test writes.
const SYSTEMCTL: &str = r#"#!/bin/sh
echo "systemctl: $*" >> "$FAKE_LOG"
case "$*" in *MainPID*) cat "$(dirname "$0")/../main-pid" 2>/dev/null ;; esac
exit 0
"#;

/// Says what it was asked to run, one argument after another, and runs nothing.
const SYSTEMD_RUN: &str = r#"#!/bin/sh
{ printf 'systemd-run:'; for arg in "$@"; do printf ' [%s]' "$arg"; done; echo; } >> "$FAKE_LOG"
exit 0
"#;

struct Rig {
    sb: Sandbox,
    _daemon: Atmd,
    repo: PathBuf,
}

impl Rig {
    /// A daemon that systemd says is the service, with a checkout in its settings.
    fn new() -> Self {
        Self::with(Sandbox::new(), true)
    }

    fn with(sb: Sandbox, repo_set: bool) -> Self {
        for (name, script) in [("systemctl", SYSTEMCTL), ("systemd-run", SYSTEMD_RUN)] {
            let path = sb.dir.path().join("bin").join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let repo = sb.dir.path().join("checkout");
        fs::create_dir(&repo).unwrap();
        fs::create_dir_all(&sb.paths.root).unwrap();
        if repo_set {
            set_repo(&sb, &repo.display().to_string());
        }
        let daemon = sb.atmd(&[]);
        let rig = Self {
            sb,
            _daemon: daemon,
            repo,
        };
        rig.main_pid(&rig._daemon.child.id().to_string());
        rig
    }

    /// What systemd answers when asked for the service's main pid.
    fn main_pid(&self, answer: &str) {
        fs::write(self.sb.dir.path().join("main-pid"), answer).unwrap();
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
}

fn set_repo(sb: &Sandbox, repo: &str) {
    fs::write(
        sb.paths.root.join("config.toml"),
        format!("[update]\nrepo = {}\n", json!(repo)),
    )
    .unwrap();
}

fn canonical(path: &Path) -> String {
    fs::canonicalize(path).unwrap().display().to_string()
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
    assert_eq!(
        rig.sb.logged("systemctl"),
        ["--user show --property=MainPID --value atmd.service"]
    );

    let printed = rig.sb.atm(&["update", ID]);
    assert!(printed.status.success(), "{printed:?}");
    assert_eq!(
        String::from_utf8_lossy(&printed.stdout),
        format!(
            "updating to {ID}\nlog: {state}/update/logs/{ID}.log\nThe result arrives as a message. \
             Channel bridges such as atm-wa are not updated.\n"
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

    for agent in ["worker", "mgr"] {
        let script = format!("run $ATM update {ID} 2>&1 ; say done");
        let sent = sb.atm(&["send", "--wait", agent, &script]);
        assert!(sent.status.success(), "{sent:?}");
    }
    let ran = sb.logged("ran");
    assert_eq!(ran.len(), 2, "{ran:?}");
    for result in ran {
        assert!(
            result.ends_with(" -> 1: atm: only the owner can update atm"),
            "{result}"
        );
    }
    // Refused before anything else: systemd was not even asked who the service is.
    assert_eq!(sb.logged("systemctl"), [""; 0]);
    assert_eq!(sb.logged("systemd-run"), [""; 0]);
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

#[test]
fn a_second_update_is_refused_while_an_updater_holds_the_lock() {
    let rig = Rig::new();
    let layout = Layout::new(&rig.sb.paths.root);
    layout.create().unwrap();
    let held = layout.try_lock().unwrap().expect("the lock is free");
    rig.refused(
        json!({"commit": ID}),
        "conflict",
        "an update is already running",
    );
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

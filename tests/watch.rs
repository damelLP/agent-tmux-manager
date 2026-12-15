//! Watch agent records across exit and daemon restart.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::CallError;
use atm_core::{address::Address, message::Message, procid::ProcId, registry::Record};
use atm_protocol::{code, HealthReport};
use atmd::launcher::LockKillReport;
use atmd::procid::{kill_session, Held, ProcIdExt, Sweep};
use atmd::registry::Registry;
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};
use support::{launch, Atmd, Sandbox};

const WAIT: Duration = Duration::from_secs(10);
const FRESH: &str = "Fresh start after atmd restarted: read your handover and carry on.";

fn until(what: &str, wait: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + wait;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn alive(id: ProcId) -> bool {
    ProcId::of(id.pid) == Some(id)
}

fn held(id: ProcId) -> Held {
    Held::open(id).unwrap().expect("process should be running")
}

fn send_exit(input: &Path) {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(input)
        .unwrap()
        .write_all(b"exit\n")
        .unwrap();
}

fn kill_daemon(atmd: &mut Atmd) {
    atmd.child.kill().unwrap();
    atmd.child.wait().unwrap();
}

fn kill_launcher(record: &Record) {
    let launcher = held(record.launcher);
    launcher.signal(libc::SIGKILL).unwrap();
    assert!(launcher.exited(WAIT).unwrap());
}

fn atm(sb: &Sandbox, args: &[&str]) {
    let out = sb.atm(args);
    assert!(out.status.success(), "atm {args:?}: {out:?}");
}

fn start_seat(sb: &Sandbox, name: &str, harness: &str, lead: Option<&str>) -> Record {
    sb.call(
        "seat.new",
        json!({"name": name, "harness": harness, "lead": lead, "dir": sb.dir.path()}),
    )
    .unwrap();
    atm(sb, &["start", "--seat", name]);
    record(sb, name).unwrap()
}

fn record(sb: &Sandbox, id: &str) -> Option<Record> {
    Registry::new(sb.paths.clone()).get(&agent_id(id)).unwrap()
}

fn wait_stopped(sb: &Sandbox, id: &str) {
    until("the watcher to remove the record", WAIT, || {
        record(sb, id).is_none()
    });
    // Wait for cleanup (and any start attempt) to release its claim, not just the removal.
    until("the watcher to release the claim", WAIT, || {
        match sb.call("stop", json!({"id": id})) {
            Err(CallError::Daemon(error)) if error.code == code::NOT_FOUND => true,
            Err(CallError::Daemon(error)) if error.code == code::CONFLICT => false,
            other => panic!("expected {id} to be stopped: {other:?}"),
        }
    });
}

fn notices(sb: &Sandbox, to: &str) -> Vec<Message> {
    let to = Address::Agent(to.into());
    fs::read_to_string(sb.paths.log())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Message>(line).ok())
        .filter(|m| m.notice && m.from == Address::Agent("atmd".into()) && m.to == to)
        .collect()
}

#[test]
fn agent_that_exits_leaves_registry() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[]);
    let _atmd = sb.atmd(&[]);
    send_exit(&record.input);
    until(
        "launcher exit and entry removal",
        Duration::from_secs(2),
        || {
            !alive(record.launcher)
                && !sb.paths.record(&agent_id("x")).exists()
                && !record.input.exists()
        },
    );
    assert!(record.output.exists());
}

#[test]
fn messaging_health_counts_a_crash_but_not_a_deliberate_stop_or_noticed_lock_kill() {
    let sb = Sandbox::scripted();
    let atmd = sb.atmd(&[]);
    let crashed = start_seat(&sb, "crashed", "claude", Some("chief"));
    start_seat(&sb, "stopped", "claude", None);
    atm(&sb, &["stop", "stopped"]);
    kill_launcher(&crashed);
    wait_stopped(&sb, "crashed");
    let noticed = start_seat(&sb, "noticed", "claude", Some("chief"));
    let report = LockKillReport {
        launcher: noticed.launcher,
        path: None,
        reason: "fixture".into(),
    };
    fs::write(
        sb.paths.lock_kill(&noticed.id),
        serde_json::to_vec(&report).unwrap(),
    )
    .unwrap();
    kill_launcher(&noticed);
    wait_stopped(&sb, "noticed");
    let log = fs::read_to_string(sb.paths.log()).unwrap();
    assert!(log.lines().any(|line| {
        let m: Message = serde_json::from_str(line).unwrap();
        m.to == Address::Agent("chief".into())
            && m.notice
            && m.from == Address::Agent("noticed".into())
    }));
    let stops = || {
        let health: HealthReport =
            serde_json::from_value(sb.call("health", json!(null)).unwrap()).unwrap();
        health
            .days
            .iter()
            .map(|day| day.unnoticed_stops)
            .sum::<usize>()
    };
    assert_eq!(stops(), 1);
    drop(atmd);
    let _reloaded = sb.atmd(&[]);
    assert_eq!(stops(), 1);
    let out = sb.atm(&["health"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("Messaging health (UTC)\n"));
    assert_eq!(text.lines().count(), 10);
    assert_eq!(
        text.lines().last(),
        Some("Silent hangs with no pending delivery are not counted.")
    );
    assert!(!text.contains("crashed"));
}

#[test]
fn messaging_health_refuses_an_ordinary_seat_on_the_wire() {
    let sb = Sandbox::scripted();
    let _atmd = sb.atmd(&[]);
    start_seat(&sb, "worker", "claude", None);
    sb.call(
        "seat.new",
        json!({"name": "chief", "harness": "claude", "manage": true, "dir": sb.dir.path()}),
    )
    .unwrap();
    atm(&sb, &["start", "--seat", "chief"]);
    for name in ["worker", "chief"] {
        atm(
            &sb,
            &[
                "send",
                name,
                "--wait",
                r#"run "$ATM" health 2>&1 ; say tried"#,
            ],
        );
    }
    let ran = sb.logged("ran");
    let [denied, permitted] = ran.as_slice() else {
        panic!("expected two calls: {ran:?}")
    };
    assert!(
        denied.contains(" -> 1: ") && denied.contains("only the owner or a manage seat"),
        "{denied}"
    );
    assert!(
        permitted.contains(" -> 0: Messaging health (UTC)"),
        "{permitted}"
    );
}

#[test]
fn reload_drops_dead_seatless_entries() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[]);
    kill_launcher(&record);
    let _atmd = sb.atmd(&[]);
    until("dead record removal", WAIT, || {
        !sb.paths.record(&agent_id("x")).exists()
    });
    assert!(!alive(record.agent));
    assert!(notices(&sb, "x").is_empty());
}

#[test]
fn reboot_starts_the_running_seat_but_not_the_one_stopped_with_atm() {
    let sb = Sandbox::scripted();
    let mut atmd = sb.atmd(&[]);
    let running = start_seat(&sb, "running", "claude", None);
    start_seat(&sb, "stopped", "claude", None);
    sb.call(
        "seat.update",
        json!({"name": "running", "model": "new-model"}),
    )
    .unwrap();
    atm(&sb, &["stop", "stopped"]);
    assert!(record(&sb, "stopped").is_none());
    kill_daemon(&mut atmd);
    kill_launcher(&running);

    let mut restarted = sb.atmd(&[]);
    until("the new run to receive the notice", WAIT, || {
        sb.logged("text").iter().any(|line| line.contains(FRESH))
    });
    let new = record(&sb, "running").unwrap();
    assert_ne!(new.launcher, running.launcher);
    assert!(!alive(running.agent));
    assert!(alive(new.launcher));
    assert_eq!(new.model.as_deref(), Some("new-model"));
    assert!(notices(&sb, "running").iter().any(|m| m.body == FRESH));
    assert!(sb.paths.agent(&running.id).join("out.1").is_file());
    assert!(record(&sb, "stopped").is_none());
    assert!(notices(&sb, "stopped").is_empty());
    assert_eq!(sb.logged("pid").len(), 3);
    atm(&sb, &["stop", "running"]);
    kill_daemon(&mut restarted);
    assert_eq!(
        restarted
            .stderr()
            .matches("atmd: started running again after restart")
            .count(),
        1
    );
}

#[cfg(not(all(
    feature = "pi",
    feature = "codex",
    feature = "agy",
    feature = "freehand"
)))]
#[test]
fn reload_keeps_but_cannot_use_a_run_with_a_disabled_harness() {
    let harness = support::DISABLED_HARNESSES[0];
    let sb = Sandbox::new();
    let mut previous = sb.atmd(&[]);
    let mut old = start_seat(&sb, "worker", "claude", None);
    kill_daemon(&mut previous);

    // Simulate records left by a build with more features, without using another binary.
    old.harness = harness.into();
    Registry::new(sb.paths.clone()).put(&old).unwrap();
    let seat = old.seat.as_ref().unwrap();
    fs::write(
        sb.paths.seat_config(seat),
        format!("harness = '{harness}'\n"),
    )
    .unwrap();
    let mut retiring = launch(&sb, "retiring", &[]);
    retiring.harness = harness.into();
    Registry::new(sb.paths.clone()).put(&retiring).unwrap();
    let missing = format!("missing Cargo feature '{harness}'");
    let refused = |args: &[&str]| {
        let out = sb.atm(args);
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && stderr.contains(&missing),
            "{args:?}: {stderr}"
        );
    };

    let mut reloaded = sb.atmd(&[]);
    refused(&["send", "worker", "hi"]);
    refused(&["trace", "worker"]);
    refused(&["interrupt", "worker"]);
    let Err(CallError::Daemon(error)) = sb.call("trace.step", json!({"id": "worker", "step": 1}))
    else {
        panic!("disabled harness has no tool results");
    };
    assert_eq!(error.code, code::REFUSED);
    assert!(error.message.contains(&missing), "{}", error.message);
    refused(&["restart", "worker"]);
    assert_eq!(record(&sb, "worker").unwrap().launcher, old.launcher);
    assert!(alive(old.launcher));
    assert!(alive(retiring.launcher));
    atm(&sb, &["stop", "retiring"]);
    assert!(record(&sb, "retiring").is_none());
    assert!(!alive(retiring.launcher));
    let started = sb.logged("pid");
    kill_daemon(&mut reloaded);
    assert!(reloaded.stderr().contains(&missing));

    // The old process dies while atmd is down; boot recovery must not start it again.
    kill_launcher(&old);
    let mut rebooted = sb.atmd(&[]);
    wait_stopped(&sb, "worker");
    assert_eq!(sb.logged("pid"), started);
    assert!(sb.paths.seat_config(seat).is_file());
    refused(&["start", "--seat", "worker"]);
    kill_daemon(&mut rebooted);
    let log = rebooted.stderr();
    assert!(
        log.lines().any(|line| {
            line.contains("Could not start worker again after atmd restarted")
                && line.contains(&missing)
        }),
        "{log}"
    );
}

#[cfg(feature = "codex")]
#[test]
fn reboot_can_restart_codex_and_store_the_notice() {
    let sb = Sandbox::new();
    let mut atmd = sb.atmd(&[]);
    let old = start_seat(&sb, "worker", "codex", None);
    kill_daemon(&mut atmd);
    kill_launcher(&old);

    let _restarted = sb.atmd(&[]);
    until("the Codex seat's notice in history", WAIT, || {
        notices(&sb, "worker").iter().any(|m| m.body == FRESH)
    });
    let new = record(&sb, "worker").unwrap();
    assert_ne!(new.launcher, old.launcher);
    assert_eq!(new.harness, "codex");
    assert!(alive(new.launcher));
}

#[test]
fn seat_whose_launcher_dies_after_reload_is_not_restarted() {
    let sb = Sandbox::scripted();
    let mut atmd = sb.atmd(&[]);
    let old = start_seat(&sb, "worker", "claude", None);
    kill_daemon(&mut atmd);
    let _restarted = sb.atmd(&[]);
    kill_launcher(&old);
    wait_stopped(&sb, "worker");
    assert!(notices(&sb, "worker").is_empty());
    assert_eq!(sb.logged("pid").len(), 1);
}

#[test]
fn failed_boot_restart_leaves_the_seat_stopped_and_notifies_its_restored_lead() {
    let sb = Sandbox::scripted();
    let mut atmd = sb.atmd(&[]);
    // Registry reload visits these names in order: both failures happen before the lead starts.
    let lead = start_seat(&sb, "z-lead", "claude", None);
    let worker = start_seat(&sb, "worker", "claude", Some("z-lead"));
    let invalid = start_seat(&sb, "invalid", "claude", Some("z-lead"));
    let deleted = start_seat(&sb, "deleted", "claude", None);
    sb.call(
        "seat.update",
        json!({"name": "worker", "dir": sb.dir.path().join("gone")}),
    )
    .unwrap();
    fs::write(
        sb.paths.seat_config(&"invalid".parse().unwrap()),
        "lead = 'z-lead'\nmanage = 'not-a-boolean'\n",
    )
    .unwrap();
    fs::remove_file(sb.paths.seat_config(&"deleted".parse().unwrap())).unwrap();
    kill_daemon(&mut atmd);
    for old in [&worker, &invalid, &deleted, &lead] {
        kill_launcher(old);
    }

    let mut restarted = sb.atmd(&[]);
    let expected = [
        "Could not start worker again after atmd restarted: ask the owner to check the atmd log",
        "Could not start invalid again after atmd restarted: ask the owner to check the atmd log",
    ];
    until(
        "the restored lead to get both failure notices",
        WAIT,
        || {
            let stored = notices(&sb, "z-lead");
            let delivered = sb.logged("text");
            expected.iter().all(|s| {
                stored.iter().any(|m| m.body == *s) && delivered.iter().any(|line| line.contains(s))
            })
        },
    );
    wait_stopped(&sb, "deleted");
    assert!(record(&sb, "worker").is_none());
    assert!(record(&sb, "invalid").is_none());
    assert_ne!(record(&sb, "z-lead").unwrap().launcher, lead.launcher);
    assert_eq!(sb.logged("pid").len(), 5);
    kill_daemon(&mut restarted);
    let stderr = restarted.stderr();
    let lead_started = stderr
        .find("atmd: started z-lead again after restart")
        .unwrap();
    let logged = [
        "Could not start worker again after atmd restarted: no such folder:",
        "Could not start invalid again after atmd restarted: invalid seat config: cannot read seat.toml",
    ];
    assert!(logged
        .iter()
        .all(|reason| stderr.find(reason).unwrap() < lead_started));
    assert!(!stderr.contains("not-a-boolean"));
    assert!(notices(&sb, "z-lead")
        .iter()
        .all(|m| !m.body.contains("not-a-boolean")));
    for reason in logged
        .into_iter()
        .chain(["Could not start deleted again after atmd restarted: seat 'deleted' not found"])
    {
        assert_eq!(
            stderr.matches(&format!("atmd: {reason}")).count(),
            1,
            "{stderr}"
        );
    }
}

#[test]
fn failed_boot_restarts_are_logged_even_if_the_lead_also_fails() {
    let sb = Sandbox::scripted();
    let mut atmd = sb.atmd(&[]);
    start_seat(&sb, "top", "claude", None);
    let lead = start_seat(&sb, "z-lead", "claude", Some("top"));
    let worker = start_seat(&sb, "worker", "claude", Some("z-lead"));
    for name in ["worker", "z-lead"] {
        sb.call(
            "seat.update",
            json!({"name": name, "dir": sb.dir.path().join("gone")}),
        )
        .unwrap();
    }
    kill_daemon(&mut atmd);
    kill_launcher(&worker);
    kill_launcher(&lead);

    let mut restarted = sb.atmd(&[]);
    wait_stopped(&sb, "worker");
    wait_stopped(&sb, "z-lead");
    until("notice for the second failure", WAIT, || {
        notices(&sb, "top").iter().any(|m| {
            m.body
                .starts_with("Could not start z-lead again after atmd restarted:")
        })
    });
    assert!(notices(&sb, "z-lead").is_empty());
    kill_daemon(&mut restarted);
    let stderr = restarted.stderr();
    for name in ["worker", "z-lead"] {
        let reason =
            format!("atmd: Could not start {name} again after atmd restarted: no such folder:");
        assert_eq!(stderr.matches(&reason).count(), 1, "{stderr}");
    }
}

#[test]
fn reload_leaves_a_dead_parked_seat_to_rollover() {
    let sb = Sandbox::scripted();
    support::write_executable(
        &sb.dir.path().join("bin/claude"),
        include_bytes!("bin/limited-claude"),
        0o755,
    );
    let mut atmd = sb.atmd(&[("FAKE_LIMIT_LOGIN", ".claude")]);
    let old = start_seat(&sb, "parked", "claude", None);
    atm(&sb, &["send", "parked", "original"]);
    fs::write(sb.dir.path().join("wait.release"), "").unwrap();
    let checkpoint = || {
        let bytes = fs::read(sb.paths.delivery(&old.id)).ok()?;
        serde_json::from_slice::<serde_json::Value>(&bytes).ok()
    };
    until("the parked checkpoint and login limit", WAIT, || {
        checkpoint().is_some_and(|s| s["parked"].is_object())
            && sb.paths.root.join("login-limits.json").is_file()
    });
    kill_daemon(&mut atmd);
    kill_launcher(&old);

    let _restarted = sb.atmd(&[]);
    // Give the watcher and the rollover worker time to inspect the dead generation.
    thread::sleep(Duration::from_millis(500));
    assert_eq!(record(&sb, "parked").unwrap().launcher, old.launcher);
    assert!(checkpoint().unwrap()["parked"].is_object());
    assert!(notices(&sb, "parked").is_empty());
    assert_eq!(sb.logged("launched"), [".claude"]);
    until("a parked seat can be stopped", WAIT, || {
        match sb.call("stop", json!({"id": "parked"})) {
            Ok(_) => true,
            Err(CallError::Daemon(error)) if error.code == code::CONFLICT => false,
            other => panic!("expected to stop the parked seat: {other:?}"),
        }
    });
}

#[test]
fn reload_spares_the_stranger() {
    // Reap the sleeper even if an assertion fails.
    struct Sleeper(Child);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let sb = Sandbox::new();
    let sleep = Sleeper(Command::new("sleep").arg("30").spawn().unwrap());
    let real = ProcId::of(sleep.0.id()).unwrap();
    let stale = ProcId {
        pid: real.pid,
        start: real.start + 1,
    };
    Registry::new(sb.paths.clone())
        .put(&Record {
            id: "x".parse().unwrap(),
            harness: "claude".to_owned(),
            model: None,
            effort: None,
            dir: sb.dir.path().to_path_buf(),
            wrapper: Vec::new(),
            args: Vec::new(),
            launcher: stale,
            agent: stale,
            input: sb.paths.input(&agent_id("x")),
            output: sb.paths.output(&agent_id("x")),
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: None,
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        })
        .unwrap();
    let _atmd = sb.atmd(&[]);
    until("stale record removal", Duration::from_secs(2), || {
        !sb.paths.record(&agent_id("x")).exists()
    });
    assert!(alive(real));
    drop(sleep);
}

#[test]
fn reload_keeps_live_entries() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[]);
    let mut atmd = sb.atmd(&[]);
    thread::sleep(Duration::from_millis(500));
    assert!(sb.paths.record(&agent_id("x")).exists());
    kill_daemon(&mut atmd);
    let _restarted = sb.atmd(&[]);
    assert!(alive(record.launcher) && alive(record.agent));
    assert_eq!(
        sb.call("stop", json!({ "id": "x" })).unwrap(),
        json!({ "id": "x", "was_running": true })
    );
    assert!(!alive(record.launcher) && !alive(record.agent));
}

#[test]
fn reload_skips_unreadable_record() {
    let sb = Sandbox::new();
    let bad = sb.paths.record(&agent_id("bad"));
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, b"{").unwrap();
    let good = launch(&sb, "good", &[]);
    let mut atmd = sb.atmd(&[]);
    send_exit(&good.input);
    until("good record removal", Duration::from_secs(2), || {
        !sb.paths.record(&agent_id("good")).exists()
    });
    kill_daemon(&mut atmd);
    let skipped = format!("atmd: skipping unreadable {}:", bad.display());
    assert!(atmd.stderr().contains(&skipped));
    assert_eq!(fs::read(bad).unwrap(), b"{");
}

#[test]
fn killed_launcher_leftovers_are_left_alone() {
    let sb = Sandbox::new();
    let record = launch(&sb, "x", &[("FAKE_CHILD", "plain")]);
    until("logged child", Duration::from_secs(2), || {
        !sb.logged("child").is_empty()
    });
    let child = ProcId::of(sb.logged("child")[0].parse().unwrap()).unwrap();
    let child_handle = held(child);
    let agent = held(record.agent);
    // The launcher's death sends SIGKILL to the agent, but the agent can still be alive when
    // a watcher wakes up and uses it to verify the session. Start atmd after both have exited
    // so cleanup sees a leftover it cannot verify.
    kill_launcher(&record);
    assert!(agent.exited(WAIT).unwrap());
    assert!(alive(child));
    let mut atmd = sb.atmd(&[]);
    until("dead record removal", Duration::from_secs(3), || {
        !sb.paths.record(&agent_id("x")).exists()
    });
    assert!(alive(child));
    kill_daemon(&mut atmd);
    let stderr = atmd.stderr();
    let warning = format!(
        "atmd: x: leftover processes in session {} cannot be verified as this agent's; left alone",
        record.launcher.pid
    );
    assert_eq!(stderr.matches(&warning).count(), 1, "{stderr}");
    child_handle.signal(libc::SIGKILL).unwrap();
    assert!(child_handle.exited(Duration::from_secs(2)).unwrap());
}

#[test]
fn old_watcher_spares_a_new_run() {
    let sb = Sandbox::new();
    let first = launch(&sb, "x", &[]);
    let _atmd = sb.atmd(&[]);
    // Keep the two launches' FIFOs separate so they never share input.
    let replacement = Sandbox::new();
    let second = launch(&replacement, "x", &[]);
    let registry = Registry::new(sb.paths.clone());
    registry.put(&second).unwrap();
    assert!(matches!(
        kill_session(first.launcher, first.agent).unwrap(),
        Sweep::Signalled(1..)
    ));
    until("old launcher exit", Duration::from_secs(2), || {
        !alive(first.launcher)
    });
    thread::sleep(Duration::from_secs(1));
    assert_eq!(
        registry.get(&agent_id("x")).unwrap().unwrap().launcher,
        second.launcher
    );
    assert!(alive(second.launcher) && alive(second.agent));
}

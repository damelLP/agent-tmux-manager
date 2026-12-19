//! Exercise agent lifetimes through the actual `atm` and `atmd` binaries.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atmd::procid::{stat, ProcIdExt};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};
use support::{Atmd, Sandbox};

#[cfg(feature = "pi")]
const FAKE_WRAPPER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-wrapper");

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn stdout(output: Output) -> String {
    assert!(
        output.status.success(),
        "atm exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn start(sb: &Sandbox, id: &str, options: &[&str]) -> Record {
    let mut args = vec!["start"];
    args.extend_from_slice(options);
    let message = stdout(sb.atm(&args));
    let pid: u32 = message
        .strip_prefix(&format!("{id} started (pid "))
        .and_then(|line| line.strip_suffix(")\n"))
        .unwrap_or_else(|| panic!("unexpected start output: {message:?}"))
        .parse()
        .unwrap();
    let record: Record =
        serde_json::from_slice(&fs::read(sb.paths.record(&agent_id(id))).unwrap()).unwrap();
    assert_eq!(record.agent.pid, pid);
    assert_running(&record);
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/cwd")).unwrap(),
        record.dir
    );
    record
}

fn alive(id: ProcId) -> bool {
    ProcId::of(id.pid) == Some(id)
}

fn assert_running(record: &Record) {
    for process in [record.agent, record.launcher] {
        assert!(alive(process), "{process:?} is not running");
    }
}

fn stop(sb: &Sandbox, record: &Record, others: &[ProcId]) {
    let id = &record.id;
    assert_eq!(stdout(sb.atm(&["stop", id])), format!("{id} stopped\n"));
    for process in [record.launcher, record.agent].iter().chain(others) {
        assert!(!alive(*process), "{process:?} survived stop of {id}");
    }
    assert!(
        !sb.paths.record(id).exists(),
        "record for {id} survived stop"
    );
    assert!(!record.input.exists(), "FIFO for {id} survived stop");
}

fn assert_no_agent(sb: &Sandbox, id: &str) {
    let output = sb.atm(&["stop", id]);
    assert!(
        !output.status.success(),
        "stop unexpectedly succeeded for {id}"
    );
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("atm: no agent '{id}'\n")
    );
}

fn kill_daemon(atmd: &mut Atmd) {
    atmd.child.kill().unwrap();
    atmd.child.wait().unwrap();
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

fn logged_process(sb: &Sandbox, key: &str) -> ProcId {
    until(key, || !sb.logged(key).is_empty());
    let pids = sb.logged(key);
    assert_eq!(pids.len(), 1, "expected one {key} in the log: {pids:?}");
    ProcId::of(pids[0].parse().unwrap()).expect("logged process should be alive")
}

fn setsid_child(sb: &Sandbox) -> ProcId {
    let child = logged_process(sb, "child");
    // The harness logs the forked PID before `setsid` necessarily runs.
    until("child to move to its own session", || {
        stat(child.pid).is_some_and(|s| s.start == child.start && s.sid == child.pid && !s.zombie)
    });
    child
}

#[cfg(feature = "pi")]
fn start_pi(sb: &Sandbox, dir: &Path, wrapper: &[&str]) -> Record {
    let mut options = vec![
        "reviewer",
        "--harness",
        "pi",
        "--model",
        "provider/fast",
        "--dir",
        dir.to_str().unwrap(),
        "--wrapper",
    ];
    options.extend_from_slice(wrapper);
    options.extend(["--", "--extra", "value"]);
    let record = start(sb, "reviewer", &options);
    assert_eq!(record.dir, dir);
    // Captured: pi 1.6.1, 2 Dec 2026. Without a seat, pi gets a seat's hiding flags.
    assert_eq!(
        sb.logged("argv").last().unwrap(),
        "--mode rpc --model provider/fast --no-extensions --no-skills --no-prompt-templates --no-context-files --extra value"
    );
    assert_eq!(sb.logged("cwd").last().unwrap(), dir.to_str().unwrap());
    record
}

#[test]
fn done_1_defaults_and_every_option() {
    let sb = Sandbox::new();
    let _atmd = sb.atmd(&[]);
    let dir = sb.dir.path().join("working folder");
    fs::create_dir(&dir).unwrap();
    let default = start(&sb, "claude-1", &["--dir", dir.to_str().unwrap()]);
    assert_eq!(default.dir, dir);
    // Captured: claude 2.1.334, 2 Dec 2026; 2.1.336, 3 Dec (the inline empty MCP config of an agent without a seat).
    assert_eq!(
        sb.logged("argv"),
        [
            r#"-p --input-format stream-json --output-format stream-json --verbose --dangerously-skip-permissions --thinking-display summarized --mcp-config {"mcpServers":{}} --strict-mcp-config"#
        ]
    );
    stop(&sb, &default, &[]);

    #[cfg(feature = "pi")]
    {
        let pi = start_pi(&sb, &dir, &[FAKE_WRAPPER]);
        assert_eq!(
            sb.logged("wrapped"),
            ["pi --mode rpc --model provider/fast --no-extensions --no-skills --no-prompt-templates --no-context-files --extra value"]
        );
        stop(&sb, &pi, &[]);
    }

    #[cfg(feature = "codex")]
    {
        let codex = start(&sb, "codex-1", &["--harness", "codex"]);
        assert_eq!(codex.dir, sb.dir.path());
        // Captured: codex-cli 0.167.0, 2 Dec 2026.
        assert_eq!(
            sb.logged("argv").last().unwrap(),
            "app-server --disable apps --disable plugins"
        );
        stop(&sb, &codex, &[]);
    }
}

#[test]
fn done_2_survives_daemon_restart() {
    let sb = Sandbox::new();
    let mut atmd = sb.atmd(&[]);
    let record = start(&sb, "claude-1", &[]);
    kill_daemon(&mut atmd);
    assert_running(&record);
    let _restarted = sb.atmd(&[]);
    assert_running(&record);
    stop(&sb, &record, &[]);
}

#[test]
fn done_3_stop_leaves_nothing() {
    let sb = Sandbox::new();
    let _atmd = sb.atmd(&[("FAKE_CHILD", "setsid")]);
    let record = start(&sb, "claude-1", &[]);
    let child = setsid_child(&sb);
    stop(&sb, &record, &[child]);
    assert_no_agent(&sb, &record.id);
}

#[test]
fn done_4_self_exit_leaves_registry() {
    let sb = Sandbox::new();
    let _atmd = sb.atmd(&[]);
    let record = start(&sb, "claude-1", &[]);
    send_exit(&record.input);
    until("the record to disappear after agent exit", || {
        !sb.paths.record(&record.id).exists()
    });
    assert!(!alive(record.agent));
    assert!(!alive(record.launcher));
}

#[cfg(feature = "pi")]
#[test]
fn done_5_wrapped() {
    for (wrapper, forks) in [
        (&[FAKE_WRAPPER][..], false),
        // Without an explicit stdin redirection, sh gives background jobs /dev/null.
        (
            &["/bin/sh", "-c", r#"exec 3<&0; "$@" <&3 3<&- & wait"#, "x"][..],
            true,
        ),
    ] {
        let sb = Sandbox::new();
        let env = [("FAKE_CHILD", "setsid")];
        let mut atmd = sb.atmd(&env);
        let record = start_pi(&sb, sb.dir.path(), wrapper);
        let harness = logged_process(&sb, "pid");
        if forks {
            assert_ne!(record.agent, harness, "wrapper did not fork");
        } else {
            assert_eq!(record.agent, harness, "wrapper did not exec");
            assert_eq!(sb.logged("wrapped").len(), 1);
        }
        let child = setsid_child(&sb);
        kill_daemon(&mut atmd);
        assert_running(&record);
        let _restarted = sb.atmd(&env);
        assert_running(&record);
        assert!(alive(harness) && alive(child));
        stop(&sb, &record, &[harness, child]);
    }
}

#[test]
fn done_6_stale_entry_spares_stranger() {
    struct Sleeper(Child);
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let sb = Sandbox::new();
    let mut atmd = sb.atmd(&[]);
    let mut record = start(&sb, "claude-1", &[]);
    kill_daemon(&mut atmd);
    // Leave the record behind, but do not orphan the actual launcher when replacing its identity.
    send_exit(&record.input);
    until("original agent and launcher to exit", || {
        !alive(record.agent) && !alive(record.launcher)
    });
    let path = sb.paths.record(&record.id);
    assert!(path.is_file());
    let sleep = Sleeper(Command::new("sleep").arg("30").spawn().unwrap());
    let real = ProcId::of(sleep.0.id()).unwrap();
    let stale = ProcId {
        start: real.start + 1,
        ..real
    };
    record.agent = stale;
    record.launcher = stale;
    fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();

    let _restarted = sb.atmd(&[]);
    // The local door may answer before stale cleanup is done; stop itself waits for this id.
    assert_no_agent(&sb, &record.id);
    assert!(!path.exists());
    assert!(alive(real), "atmd signalled the unrelated sleeper");
}

#[test]
fn two_agents_are_independent() {
    let sb = Sandbox::new();
    let _atmd = sb.atmd(&[]);
    let first = start(&sb, "first", &["first"]);
    let second = start(&sb, "second", &["second"]);
    stop(&sb, &first, &[]);
    assert_running(&second);
    stop(&sb, &second, &[]);
}

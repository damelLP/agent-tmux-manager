#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_cli::client::CallError;
use atm_core::procid::ProcId;
use atm_core::registry::Record;
use atm_protocol::{StartResult, StatusLine, Work};
use atmd::procid::ProcIdExt;
use atmd::registry::Registry;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use support::{alive, Sandbox};

#[cfg(feature = "pi")]
const FAKE_WRAPPER: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/bin/fake-wrapper");

fn start(sandbox: &Sandbox, params: Value) -> StartResult {
    serde_json::from_value(sandbox.call("start", params).unwrap()).unwrap()
}

fn error(sandbox: &Sandbox, params: Value, code: &str) -> String {
    let Err(CallError::Daemon(error)) = sandbox.call("start", params) else {
        panic!("expected daemon error {code}");
    };
    assert_eq!(error.code, code, "{}", error.message);
    error.message
}

fn record(sandbox: &Sandbox, id: &str) -> Record {
    Registry::new(sandbox.paths.clone())
        .get(&agent_id(id))
        .unwrap()
        .unwrap()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn write_input(sandbox: &Sandbox, id: &str, line: &str) {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(sandbox.paths.input(&agent_id(id)))
        .unwrap()
        .write_all(format!("{line}\n").as_bytes())
        .unwrap();
}

fn subfolder(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    let path = sandbox.dir.path().join(name);
    fs::create_dir(&path).unwrap();
    path
}

/// Has the scripted agent `id` run `command`. Returns `<exit code>: <what it printed>`.
fn agent_runs(sandbox: &Sandbox, id: &str, command: &str) -> String {
    let before = sandbox.logged("ran").len();
    let command = format!("{command} 2>&1");
    let body = format!("run {command} ; say done");
    sandbox
        .call("send", json!({"to": id, "body": body}))
        .unwrap();
    until(&command, || sandbox.logged("ran").len() > before);
    let ran = sandbox.logged("ran").swap_remove(before);
    ran.strip_prefix(&format!("{command} -> "))
        .unwrap_or_else(|| panic!("unexpected log line: {ran}"))
        .to_owned()
}

/// Starts `id`, has the fake echo `line`, and stops it once the line is in its output.
fn run_once(sandbox: &Sandbox, id: &str, line: &str) {
    start(sandbox, json!({"dir":sandbox.dir.path(), "id":id}));
    write_input(sandbox, id, line);
    let output = sandbox.paths.output(&agent_id(id));
    let deadline = Instant::now() + Duration::from_secs(2);
    while fs::read_to_string(&output).unwrap() != format!("{line}\n") {
        assert!(Instant::now() < deadline, "timed out waiting for {line}");
        thread::sleep(Duration::from_millis(5));
    }
    sandbox.call("stop", json!({ "id": id })).unwrap();
}

#[test]
fn start_refuses_daemon_name_for_throwaway_agents() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    let out = sb.atm(&["start", "atmd"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("'atmd' is reserved for daemon notices"));
    assert!(!sb.paths.agent(&agent_id("atmd")).exists());
}

#[test]
fn defaults() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let result = start(&sandbox, json!({"dir":sandbox.dir.path()}));

    assert_eq!(result.id, "claude-1");
    assert!(alive(result.pid));
    // Without a seat, claude gets what a seat with no MCPs gets: an empty MCP config (inline), and only that.
    assert_eq!(
        sandbox.logged("argv"),
        [
            r#"-p --input-format stream-json --output-format stream-json --verbose --dangerously-skip-permissions --thinking-display summarized --mcp-config {"mcpServers":{}} --strict-mcp-config"#
        ]
    );
    assert!(!sandbox.paths.seat_runtime(&agent_id("claude-1")).exists());
    let saved = record(&sandbox, &result.id);
    assert_eq!(saved.launcher, ProcId::of(saved.launcher.pid).unwrap());
    assert_eq!(saved.agent, ProcId::of(result.pid).unwrap());
    assert_eq!(saved.harness, "claude");
    assert_eq!(
        fs::metadata(sandbox.paths.agent(&agent_id(&result.id)))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
}

#[cfg(feature = "pi")]
#[test]
fn login_lists_narrow_same_harness_children_without_blocking_pi_default() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let [a, b, c] = ["A", "B", "C"].map(|s| tmp.path().join(s));
    for dir in [&a, &b, &c] {
        fs::create_dir(dir).unwrap();
    }
    let cli = |args: &[&str]| {
        let out = sb.atm(args);
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    cli(&[
        "seat",
        "new",
        "chief",
        "--manage",
        "--login",
        a.to_str().unwrap(),
        "--login",
        b.to_str().unwrap(),
    ]);
    assert!(cli(&["seat", "show", "chief"]).contains(b.to_str().unwrap()));
    cli(&["start", "--seat", "chief"]);
    let run = |cmd: &str| agent_runs(&sb, "chief", &format!(r#""$ATM" {cmd}"#));
    assert!(run("start inherited").starts_with("0:"));
    assert_eq!(
        record(&sb, "inherited").grants.logins,
        Some(vec![a.clone(), b.clone()])
    );
    assert!(run(&format!("start smaller --login {}", b.display())).starts_with("0:"));
    assert_eq!(
        record(&sb, "smaller").grants.custom_auth_dir,
        Some(b.clone())
    );
    assert!(run(&format!(
        "start wider --login {} --login {}",
        b.display(),
        c.display()
    ))
    .starts_with("1:"));
    assert!(!sb.paths.agent(&agent_id("wider")).exists());
    assert!(run("start pic --harness pi").starts_with("0:"));
    assert_eq!(record(&sb, "pic").grants.custom_auth_dir, None);
    assert!(run(&format!(
        "start badpi --harness pi --auth-dir {}",
        a.display()
    ))
    .starts_with("1:"));
    assert!(run("seat update chief --clear-logins").starts_with("1:"));
    cli(&["seat", "update", "chief", "--clear-logins"]);
    assert!(!cli(&["seat", "show", "chief"]).contains(b.to_str().unwrap()));
    for name in ["inherited", "smaller", "pic", "chief"] {
        cli(&["stop", name]);
    }
}

#[cfg(feature = "pi")]
#[test]
fn every_option() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path().join("sub folder");
    fs::create_dir(&dir).unwrap();
    let result = start(
        &sandbox,
        json!({
            "id":"reviewer", "harness":"pi", "model":"m1", "dir":dir,
            "wrapper":["/usr/bin/env", "W=1"], "args":["--x"]
        }),
    );

    assert_eq!(result.id, "reviewer");
    assert_eq!(
        sandbox.logged("argv"),
        ["--mode rpc --model m1 --no-extensions --no-skills --no-prompt-templates --no-context-files --x"]
    );
    assert_eq!(sandbox.logged("cwd"), [dir.to_str().unwrap()]);
    let env = fs::read(format!("/proc/{}/environ", result.pid)).unwrap();
    assert!(env.split(|&byte| byte == 0).any(|entry| entry == b"W=1"));
    let saved = record(&sandbox, "reviewer");
    assert_eq!(saved.model.as_deref(), Some("m1"));
    assert_eq!(saved.dir, dir);
    assert_eq!(saved.wrapper, ["/usr/bin/env", "W=1"]);
    assert_eq!(saved.args, ["--x"]);
    assert_eq!(saved.input, sandbox.paths.input(&agent_id("reviewer")));
    assert_eq!(saved.output, sandbox.paths.output(&agent_id("reviewer")));
}

#[cfg(feature = "codex")]
#[test]
fn codex_starts() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    let result = start(&sandbox, json!({"dir":dir, "harness":"codex"}));

    assert_eq!(result.id, "codex-1");
    assert_eq!(
        sandbox.logged("argv"),
        ["app-server --disable apps --disable plugins"]
    );
}

#[cfg(feature = "agy")]
#[test]
fn agy_gets_the_atm_and_socket_folders() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let result = start(
        &sandbox,
        json!({"dir": sandbox.dir.path(), "harness": "agy", "args": ["--x"]}),
    );

    assert_eq!(result.id, "agy-1");
    // agy's own command sandbox sees only these folders: atm's and atmd's socket folder, ahead of the caller's.
    let atm_dir = Path::new(env!("CARGO_BIN_EXE_atmd")).parent().unwrap();
    assert_eq!(
        sandbox.logged("argv"),
        [format!(
            "--input-format stream-json --output-format stream-json --dangerously-skip-permissions --add-dir {} --add-dir {} --x",
            atm_dir.display(),
            sandbox.paths.run().display()
        )]
    );
    // The record keeps what the caller asked for, not what atm added.
    assert_eq!(record(&sandbox, "agy-1").args, ["--x"]);
}

#[test]
fn refuses_running_id() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let params = json!({"dir":sandbox.dir.path(), "id":"reviewer"});
    let result = start(&sandbox, params.clone());
    assert_eq!(
        error(&sandbox, params, "conflict"),
        format!("reviewer is already running (pid {})", result.pid)
    );
    assert_eq!(sandbox.logged("pid"), [result.pid.to_string()]);
}

#[test]
fn generated_ids_count_up() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let params = json!({"dir":sandbox.dir.path()});
    assert_eq!(start(&sandbox, params.clone()).id, "claude-1");
    assert_eq!(start(&sandbox, params).id, "claude-2");
}

/// `start` and `stop` ask who is calling, and a record that cannot be read may be the caller's own: until it is
/// gone nobody is told from an agent, so nobody is let through (`who.rs`).
#[test]
fn unreadable_records_refuse_start_and_stop() {
    // Each says what cannot be read, so the owner can fix it: a broken record file is theirs to remove.
    let broken_record = |sandbox: &Sandbox| {
        fs::create_dir(sandbox.paths.agent(&agent_id("claude-1"))).unwrap();
        fs::write(sandbox.paths.record(&agent_id("claude-1")), "broken record").unwrap();
        format!(
            "cannot tell who is calling: cannot read {} (expected value at line 1 column 1); remove that file",
            sandbox.paths.record(&agent_id("claude-1")).display()
        )
    };
    let unusable_agents_folder = |sandbox: &Sandbox| {
        fs::remove_dir(sandbox.paths.agents()).unwrap();
        fs::write(sandbox.paths.agents(), "not a directory").unwrap();
        format!(
            "cannot tell who is calling: cannot read {} (Not a directory (os error 20))",
            sandbox.paths.agents().display()
        )
    };
    for breakage in [
        &broken_record as &dyn Fn(&Sandbox) -> String,
        &unusable_agents_folder,
    ] {
        let sandbox = Sandbox::new();
        let _daemon = sandbox.atmd(&[]);
        let expected = breakage(&sandbox);
        for (method, params) in [
            ("start", json!({"dir":sandbox.dir.path()})),
            ("stop", json!({"id":"claude-1"})),
        ] {
            let Err(CallError::Daemon(error)) = sandbox.call(method, params) else {
                panic!("expected {method} to be refused");
            };
            assert_eq!(
                (error.code.as_str(), error.message.as_str()),
                ("refused", expected.as_str())
            );
        }
        assert!(!sandbox.paths.agent(&agent_id("claude-2")).exists());
    }
}

#[test]
fn bad_inputs() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    let missing = dir.join("missing");
    for (params, message) in [
        (
            json!({"dir":dir, "harness":"nope"}),
            "unknown harness 'nope' (known: claude, pi, codex, agy, freehand)".into(),
        ),
        (
            json!({"dir":missing}),
            format!("no such folder: {}", missing.display()),
        ),
        (json!({"dir":"."}), "no such folder: .".into()),
        (
            json!({"dir":dir, "id":"a/b"}),
            "bad id 'a/b': use letters, digits, '.', '_' or '-', at most 64".into(),
        ),
    ] {
        assert_eq!(error(&sandbox, params, "invalid_params"), message);
        assert_eq!(fs::read_dir(sandbox.paths.agents()).unwrap().count(), 0);
    }
}

#[test]
fn sandbox_errors_are_refusals_that_leave_nothing() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    for (config, code, message) in [
        (
            json!({"env": {"PATH": "/x"}}),
            "invalid_params",
            "reserved environment variable 'PATH' cannot be set in [sandbox].env",
        ),
        (
            json!({"git": "nobody"}),
            "invalid_params",
            "invalid git identity 'nobody': expected 'Name <email>'",
        ),
        (
            json!({"rw": ["/"]}),
            "refused",
            "forbidden mount path /: filesystem root '/' cannot be mounted",
        ),
    ] {
        assert_eq!(
            error(&sandbox, json!({"dir": dir, "sandbox": config}), code),
            message
        );
        assert_eq!(fs::read_dir(sandbox.paths.agents()).unwrap().count(), 0);
    }
    let missing = dir.join("missing");
    let message = error(
        &sandbox,
        json!({"dir": dir, "sandbox": {"ro": [missing]}}),
        "invalid_params",
    );
    assert!(
        message.starts_with(&format!("missing folder {}: ", missing.display())),
        "{message}"
    );
}

#[test]
fn missing_harness_is_refused() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[("PATH", "/nonexistent")]);
    assert_eq!(
        error(&sandbox, json!({"dir":sandbox.dir.path()}), "refused"),
        "claude is not on atmd's PATH"
    );
    assert_eq!(fs::read_dir(sandbox.paths.agents()).unwrap().count(), 0);
}

#[cfg(not(all(
    feature = "pi",
    feature = "codex",
    feature = "agy",
    feature = "freehand"
)))]
#[test]
fn disabled_harness_cannot_launch_but_its_saved_seat_is_listed() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    for &harness in support::DISABLED_HARNESSES {
        let name = format!("old-{harness}");
        let seat = name.parse().unwrap();
        let refused = |args: &[&str]| {
            let out = sb.atm(args);
            assert!(!out.status.success(), "{args:?}");
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(stderr.contains(&format!("harness '{harness}'")), "{stderr}");
            assert!(
                stderr.contains(&format!("missing Cargo feature '{harness}'")),
                "{stderr}"
            );
        };
        refused(&["seat", "new", &name, "--harness", harness]);
        assert!(!sb.paths.seat(&seat).exists());
        refused(&["start", &name, "--harness", harness]);

        assert!(sb.atm(&["seat", "new", &name]).status.success());
        refused(&["seat", "update", &name, "--harness", harness]);
        fs::write(
            sb.paths.seat_config(&seat),
            format!("harness = '{harness}'\n"),
        )
        .unwrap();
        let list = sb.atm(&["seat", "list"]);
        assert!(list.status.success());
        assert!(String::from_utf8(list.stdout).unwrap().contains(&name));
        refused(&["start", "--seat", &name]);
        assert!(!sb.paths.agent(&agent_id(&name)).exists());
        assert!(sb.paths.seat_config(&seat).is_file());
    }
    assert!(sb.logged("argv").is_empty());
}

#[test]
fn missing_wrapper_fails_inside_the_box() {
    // The launcher runs bwrap and bwrap runs the wrapper, so a missing wrapper is bwrap's failure, in the output.
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let output = sandbox.paths.output(&agent_id("claude-1"));
    assert_eq!(
        error(
            &sandbox,
            json!({"dir":sandbox.dir.path(), "wrapper":["/no/such/wrapper"]}),
            "refused",
        ),
        format!(
            "claude-1 exited at once; its output is in {}\nLast output:\n  bwrap: execvp /no/such/wrapper: No such file or directory",
            output.display()
        )
    );
    // Captured: bubblewrap 0.13.1, 2 Dec 2026.
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        "bwrap: execvp /no/such/wrapper: No such file or directory\n"
    );
    assert!(!sandbox.paths.scratch(&agent_id("claude-1")).exists());
}

#[test]
fn start_cli_reports_the_last_output_of_an_early_exit() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let wrapper = sandbox.dir.path().join("fail-wrapper");
    support::write_executable(
        &wrapper,
        br#"#!/bin/sh
printf '%s\n' 'old output' two three four five six seven
printf 'cannot initialize\033[2J\n' >&2
exit 1
"#,
        0o700,
    );
    let result = sandbox.atm(&["start", "broken", "--wrapper", wrapper.to_str().unwrap()]);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty(), "{:?}", result.stdout);
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("broken exited at once"), "{stderr}");
    assert!(stderr.contains(r"cannot initialize\u{1b}[2J"), "{stderr}");
    assert!(!stderr.contains("old output"), "{stderr}");
    assert!(!stderr.contains('\x1b'), "{stderr}");
}

#[test]
fn failed_start_keeps_earlier_outputs() {
    let sandbox = Sandbox::new();
    // A bwrap the launcher cannot run.
    let bwrap = sandbox.dir.path().join("not-executable");
    fs::write(&bwrap, "").unwrap();
    let _daemon = sandbox.atmd(&[("ATM_CORE_BWRAP", bwrap.to_str().unwrap())]);
    let folder = sandbox.paths.agent(&agent_id("x"));
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("out.1"), "one\n").unwrap();
    fs::write(sandbox.paths.output(&agent_id("x")), "two\n").unwrap();
    let message = error(
        &sandbox,
        json!({"dir":sandbox.dir.path(), "id":"x"}),
        "refused",
    );
    assert!(message.contains(bwrap.to_str().unwrap()), "{message}");

    assert_eq!(fs::read_to_string(folder.join("out.1")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(folder.join("out.2")).unwrap(), "two\n");
    assert!(!sandbox.paths.output(&agent_id("x")).exists());
    assert!(!sandbox.paths.input(&agent_id("x")).exists());
    assert!(!sandbox.paths.scratch(&agent_id("x")).exists());

    // An agent with no earlier output leaves no folder at all.
    error(&sandbox, json!({"dir":sandbox.dir.path()}), "refused");
    assert!(!sandbox.paths.agent(&agent_id("claude-1")).exists());
}

#[test]
fn agent_that_exits_at_once_is_refused() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[("FAKE_EXIT", "3")]);
    assert_eq!(
        error(&sandbox, json!({"dir":sandbox.dir.path()}), "refused"),
        format!(
            "claude-1 exited at once; its output is in {}",
            sandbox.paths.output(&agent_id("claude-1")).display()
        )
    );
    assert!(Registry::new(sandbox.paths.clone())
        .get(&agent_id("claude-1"))
        .unwrap()
        .is_none());
    assert!(!sandbox.paths.input(&agent_id("claude-1")).exists());
    assert!(sandbox.paths.output(&agent_id("claude-1")).is_file());
    assert!(!sandbox.paths.scratch(&agent_id("claude-1")).exists());
}

#[test]
fn start_keeps_the_previous_runs_output() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    run_once(&sandbox, "x", "one");
    run_once(&sandbox, "x", "two");
    start(&sandbox, json!({"dir":sandbox.dir.path(), "id":"x"}));

    let folder = sandbox.paths.agent(&agent_id("x"));
    assert_eq!(fs::read_to_string(folder.join("out.1")).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(folder.join("out.2")).unwrap(), "two\n");
    assert_eq!(
        fs::read_to_string(sandbox.paths.output(&agent_id("x"))).unwrap(),
        ""
    );
}

#[test]
fn atmd_needs_a_home_folder() {
    let sandbox = Sandbox::new();
    for home in [None, Some("/no/such/home")] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_atmd"));
        command
            .env("ATM_CORE_HOME", &sandbox.paths.root)
            .env_remove("HOME")
            .stderr(Stdio::piped());
        if let Some(home) = home {
            command.env("HOME", home);
        }
        let mut daemon = support::Atmd {
            child: command.spawn().unwrap(),
        };
        until("atmd to refuse to run", || {
            daemon.child.try_wait().unwrap().is_some()
        });
        assert_eq!(
            daemon.stderr(),
            "atmd: HOME is not set to an existing folder\n"
        );
        assert!(!sandbox.paths.socket().exists());
    }
}

#[test]
fn record_keeps_what_the_box_was_given() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    let (shared, docs) = (subfolder(&sandbox, "shared"), subfolder(&sandbox, "docs"));
    start(
        &sandbox,
        json!({
            "dir": dir, "id": "chief", "manage": true,
            "sandbox": {"rw": [shared], "ro": [docs], "offline": true}
        }),
    );

    let saved = record(&sandbox, "chief");
    assert!(saved.manage);
    assert_eq!(saved.sandbox.rw, std::slice::from_ref(&shared));
    assert_eq!(saved.sandbox.ro, std::slice::from_ref(&docs));
    assert!(saved.sandbox.offline);
    assert_eq!(saved.grants.writable, [dir.to_path_buf(), shared]);
    assert_eq!(saved.grants.readable, [docs]);
    assert_eq!(saved.grants.harness, Some(atm_sandbox::HarnessKind::Claude));
    assert_eq!(saved.grants.custom_auth_dir, None);
    assert!(saved.grants.offline && saved.grants.manage && !saved.grants.has_wrapper);
}

#[test]
fn the_box_gets_its_own_environment_and_login() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[("LEAKED", "from atmd")]);
    let result = start(
        &sandbox,
        json!({"dir": sandbox.dir.path(), "sandbox": {"env": {"EXTRA": "1"}}}),
    );

    let environ = fs::read(format!("/proc/{}/environ", result.pid)).unwrap();
    let env: Vec<&[u8]> = environ.split(|&byte| byte == 0).collect();
    let has = |entry: String| env.contains(&entry.as_bytes());
    let home = sandbox.user_home();
    assert!(has(format!("HOME={}", home.display())));
    assert!(has(format!("CLAUDE_CONFIG_DIR={}/.claude", home.display())));
    assert!(has(format!(
        "ATM_CORE_HOME={}",
        sandbox.paths.root.display()
    )));
    assert!(has("EXTRA=1".into()));
    assert!(!has("LEAKED=from atmd".into()));
    // The harness's settings are locked before the agent runs; the placeholder is made first.
    assert!(home.join(".claude/settings.json").is_file());
}

#[cfg(feature = "pi")]
#[test]
fn wrapper_runs_inside_sandbox_command_not_before_bwrap() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let result = start(
        &sandbox,
        json!({"dir": sandbox.dir.path(), "harness": "pi", "wrapper": [FAKE_WRAPPER]}),
    );

    // What bwrap was told to run inside the box: the wrapper, then the harness.
    assert_eq!(
        sandbox.logged("boxed"),
        [format!("{FAKE_WRAPPER} pi --mode rpc --no-extensions --no-skills --no-prompt-templates --no-context-files")]
    );
    assert_eq!(
        sandbox.logged("wrapped"),
        ["pi --mode rpc --no-extensions --no-skills --no-prompt-templates --no-context-files"]
    );
    // The launcher's child is bwrap itself; here the stand-in became the wrapper, which became the harness.
    assert_eq!(sandbox.logged("pid"), [result.pid.to_string()]);
    assert_eq!(record(&sandbox, "pi-1").wrapper, [FAKE_WRAPPER]);
}

#[test]
fn scratch_is_created_on_start_and_removed_on_stop_while_output_stays() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    start(&sandbox, json!({"dir": sandbox.dir.path(), "id": "x"}));
    let scratch = sandbox.paths.scratch(&agent_id("x"));
    assert!(scratch.join("tmp").is_dir());
    assert_eq!(
        fs::metadata(&scratch).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::write(scratch.join("tmp/left-behind"), "x").unwrap();

    sandbox.call("stop", json!({"id": "x"})).unwrap();
    assert!(!scratch.exists());
    assert!(sandbox.paths.output(&agent_id("x")).is_file());
    assert_eq!(
        fs::read_dir(sandbox.paths.agent(&agent_id("x")))
            .unwrap()
            .count(),
        1,
        "only the output stays"
    );
}

#[test]
fn scratch_is_removed_when_the_agent_exits_by_itself() {
    let sandbox = Sandbox::new();
    let daemon = sandbox.atmd(&[]);
    for id in ["watched", "reloaded"] {
        start(&sandbox, json!({"dir": sandbox.dir.path(), "id": id}));
        assert!(sandbox.paths.scratch(&agent_id(id)).is_dir());
    }
    let gone = |id: &str| !sandbox.paths.record(&agent_id(id)).exists();

    write_input(&sandbox, "watched", "exit");
    until("the watcher to drop the entry", || gone("watched"));
    assert!(!sandbox.paths.scratch(&agent_id("watched")).exists());

    // An agent that goes while atmd is down is dropped, scratch and all, when atmd is back.
    let launcher = record(&sandbox, "reloaded").launcher;
    drop(daemon);
    write_input(&sandbox, "reloaded", "exit");
    until("the launcher to exit", || !alive(launcher.pid));
    assert!(sandbox.paths.scratch(&agent_id("reloaded")).is_dir());
    let _daemon = sandbox.atmd(&[]);
    until("reload to drop the entry", || gone("reloaded"));
    assert!(!sandbox.paths.scratch(&agent_id("reloaded")).exists());
}

#[test]
fn worker_agent_cannot_start_or_stop_agents() {
    let sandbox = Sandbox::scripted();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    start(&sandbox, json!({"dir": dir, "id": "worker"}));
    let other = start(&sandbox, json!({"dir": dir, "id": "other"}));

    for command in [r#""$ATM" start more"#, r#""$ATM" stop other"#] {
        assert_eq!(
            agent_runs(&sandbox, "worker", command),
            "1: atm: worker is not allowed to manage agents"
        );
    }
    assert!(!sandbox.paths.agent(&agent_id("more")).exists());
    assert!(alive(other.pid));
    assert!(sandbox.paths.record(&agent_id("other")).is_file());
}

#[test]
fn manager_agent_can_start_and_stop_within_its_grants_and_is_refused_outside() {
    let sandbox = Sandbox::scripted();
    let daemon = sandbox.atmd(&[]);
    let [home, sub_a, sub_b] = ["chief", "a", "b"].map(|name| subfolder(&sandbox, name));
    start(
        &sandbox,
        json!({"dir": home, "id": "chief", "manage": true, "sandbox": {"rw": [sub_a]}}),
    );
    let start_in = |id: &str, dir: &Path| format!(r#""$ATM" start {id} --dir {}"#, dir.display());
    let outside = format!(
        "1: atm: privilege escalation refused: writable path {} is outside caller's writable grants",
        sub_b.display()
    );

    let args = agent_runs(
        &sandbox,
        "chief",
        &format!("{} -- --test-argument", start_in("args-test", &sub_a)),
    );
    assert!(args.starts_with("1: atm:"), "{args}");
    assert!(
        args.contains("--model") && args.contains("--effort"),
        "{args}"
    );
    assert!(!sandbox.paths.agent(&agent_id("args-test")).exists());
    for field in ["model", "effort"] {
        let invalid = agent_runs(
            &sandbox,
            "chief",
            &format!("{} --{field}=-bad", start_in("bad-word", &sub_a)),
        );
        assert!(
            invalid.starts_with(&format!("1: atm: {field} must be")),
            "{invalid}"
        );
    }
    assert!(!sandbox.paths.agent(&agent_id("bad-word")).exists());
    #[cfg(feature = "pi")]
    {
        // Another harness's default login is no wider than the chief's own grants.
        let cross = agent_runs(
            &sandbox,
            "chief",
            &format!("{} --harness pi", start_in("cross", &sub_a)),
        );
        assert!(cross.starts_with("0: cross started (pid "), "{cross}");
        assert_eq!(record(&sandbox, "cross").harness, "pi");
        assert_eq!(
            agent_runs(&sandbox, "chief", r#""$ATM" stop cross"#),
            "0: cross stopped"
        );
    }
    let started = agent_runs(
        &sandbox,
        "chief",
        &format!(
            "{} --model m-worker --effort high",
            start_in("worker", &sub_a)
        ),
    );
    assert!(started.starts_with("0: worker started (pid "), "{started}");
    let worker = record(&sandbox, "worker");
    assert_eq!(worker.model.as_deref(), Some("m-worker"));
    assert_eq!(worker.effort.as_deref(), Some("high"));
    assert_eq!(worker.grants.writable, std::slice::from_ref(&sub_a));
    assert!(!worker.manage);

    assert_eq!(
        agent_runs(&sandbox, "chief", &start_in("bad", &sub_b)),
        outside
    );
    assert!(!sandbox.paths.agent(&agent_id("bad")).exists());

    assert_eq!(
        agent_runs(&sandbox, "chief", r#""$ATM" stop worker"#),
        "0: worker stopped"
    );
    assert!(!alive(worker.agent.pid));

    // The bound is the chief's record, so it holds for an atmd that never saw the chief start.
    drop(daemon);
    let _daemon = sandbox.atmd(&[]);
    assert_eq!(
        agent_runs(&sandbox, "chief", &start_in("bad", &sub_b)),
        outside
    );
    let started = agent_runs(&sandbox, "chief", &start_in("worker", &sub_a));
    assert!(started.starts_with("0: worker started (pid "), "{started}");
}

/// Sandbox design, amended 3 Dec: `[sandbox].personal` shows an agent without a seat the owner's personal setup, so it
/// gets no seat runtime and none of a seat's flags; a seat never takes it.
#[test]
fn personal_shows_a_bare_agent_the_owners_setup_and_a_seat_refuses_it() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    let harnesses = [
        (
            "claude",
            "-p --input-format stream-json --output-format stream-json --verbose --dangerously-skip-permissions --thinking-display summarized",
        ),
        #[cfg(feature = "pi")]
        ("pi", "--mode rpc"),
        #[cfg(feature = "codex")]
        ("codex", "app-server"),
        #[cfg(feature = "freehand")]
        ("freehand", "--model gpt-6.2-astra acp"),
    ];
    for (harness, argv) in harnesses {
        let id = format!("{harness}-open");
        start(
            &sandbox,
            json!({"dir": dir, "id": id, "harness": harness, "sandbox": {"personal": true}}),
        );
        assert_eq!(sandbox.logged("argv").last().unwrap(), argv);
        assert!(!sandbox.paths.seat_runtime(&agent_id(&id)).exists());
        let saved = record(&sandbox, &id);
        assert!(saved.sandbox.personal && saved.grants.personal);
        sandbox.call("stop", json!({ "id": id })).unwrap();
    }
    // Without it, the record says it is hidden, and still nothing is written in the state folder for it to mount.
    let harnesses = [
        "claude",
        #[cfg(feature = "pi")]
        "pi",
        #[cfg(feature = "codex")]
        "codex",
        #[cfg(feature = "agy")]
        "agy",
        #[cfg(feature = "freehand")]
        "freehand",
    ];
    for harness in harnesses {
        let id = format!("{harness}-hidden");
        start(&sandbox, json!({"dir": dir, "id": id, "harness": harness}));
        assert!(!sandbox.paths.seat_runtime(&agent_id(&id)).exists());
        assert!(!record(&sandbox, &id).grants.personal);
        sandbox.call("stop", json!({ "id": id })).unwrap();
    }

    // Refused when a seat's config is written, so a seat.toml naming it never comes from atm.
    let refused_call = |method: &str, params: Value| {
        let Err(CallError::Daemon(error)) = sandbox.call(method, params) else {
            panic!("{method} took personal");
        };
        assert_eq!(error.code, "refused", "{}", error.message);
        assert!(
            error.message.contains("a seat never sees"),
            "{}",
            error.message
        );
    };
    refused_call(
        "seat.new",
        json!({"name": "open", "sandbox": {"personal": true}}),
    );
    assert!(!sandbox.paths.seat_config(&"open".parse().unwrap()).exists());
    new_seat(&sandbox, json!({"name": "reviewer"}));
    let written =
        fs::read_to_string(sandbox.paths.seat_config(&"reviewer".parse().unwrap())).unwrap();
    assert!(
        written.contains("[sandbox]\n") && !written.contains("personal"),
        "{written}"
    );
    refused_call(
        "seat.update",
        json!({"name": "reviewer", "sandbox": {"personal": true}}),
    );
    assert_eq!(
        fs::read_to_string(sandbox.paths.seat_config(&"reviewer".parse().unwrap())).unwrap(),
        written
    );

    // And at start: from the start's own [sandbox], or from a hand-edited seat.toml.
    for (start_sandbox, toml) in [
        (json!({"personal": true}), written.clone()),
        (
            json!({}),
            written.replacen("[sandbox]\n", "[sandbox]\npersonal = true\n", 1),
        ),
    ] {
        fs::write(
            sandbox.paths.seat_config(&"reviewer".parse().unwrap()),
            toml,
        )
        .unwrap();
        let refused = error(
            &sandbox,
            json!({"dir": dir, "seat": "reviewer", "sandbox": start_sandbox}),
            "refused",
        );
        assert!(refused.contains("a seat never sees"), "{refused}");
        assert!(!sandbox.paths.agent(&agent_id("reviewer")).exists());
    }
}

#[test]
fn manager_agent_gives_personal_only_when_it_has_it() {
    let sandbox = Sandbox::scripted();
    let _daemon = sandbox.atmd(&[]);
    let [hidden, open] = ["hidden", "open"].map(|name| subfolder(&sandbox, name));
    for (id, dir, personal) in [("hidden", &hidden, false), ("open", &open, true)] {
        start(
            &sandbox,
            json!({"dir": dir, "id": id, "manage": true, "sandbox": {"personal": personal}}),
        );
        fs::write(
            dir.join("child.md"),
            "+++\n[sandbox]\npersonal = true\n+++\n",
        )
        .unwrap();
    }
    let start_child = |dir: &Path| {
        format!(
            r#""$ATM" start child --dir {0} -f {0}/child.md"#,
            dir.display()
        )
    };

    assert_eq!(
        agent_runs(&sandbox, "hidden", &start_child(&hidden)),
        "1: atm: privilege escalation refused: agent callers cannot show the owner's personal setup when they do not see it"
    );
    assert!(!sandbox.paths.agent(&agent_id("child")).exists());

    let started = agent_runs(&sandbox, "open", &start_child(&open));
    assert!(started.starts_with("0: child started (pid "), "{started}");
    assert!(record(&sandbox, "child").grants.personal);
}

/// Every path below `dir`, sorted; none when `dir` is missing.
fn tree(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(tree(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

/// Task s10: the bound is checked on what was resolved before anything is written, so a refused start leaves no
/// placeholder (a git `commondir`, a claude project folder) in a folder outside the manager's grants.
#[test]
fn a_refused_managed_start_leaves_the_named_folder_unchanged() {
    let sandbox = Sandbox::scripted();
    let _daemon = sandbox.atmd(&[]);
    let [home, outside] = ["chief", "outside"].map(|name| subfolder(&sandbox, name));
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&outside)
        .status()
        .unwrap();
    assert!(git.success());
    start(
        &sandbox,
        json!({"dir": home, "id": "chief", "manage": true}),
    );
    let projects = sandbox.user_home().join(".claude/projects");
    let before = (tree(&outside), tree(&projects));
    assert!(!outside.join(".git/commondir").exists());

    let refused = agent_runs(
        &sandbox,
        "chief",
        &format!(r#""$ATM" start bad --dir {}"#, outside.display()),
    );
    assert!(
        refused.starts_with("1: atm: privilege escalation refused"),
        "{refused}"
    );
    assert_eq!((tree(&outside), tree(&projects)), before);
    assert!(!sandbox.paths.agent(&agent_id("bad")).exists());
}

/// Creates a seat as a person would, with `atm seat new`.
fn new_seat(sandbox: &Sandbox, params: Value) {
    sandbox.call("seat.new", params).unwrap();
}

/// A shared skill `name` in `<state>/skills/`.
#[cfg(feature = "pi")]
fn shared_skill(sandbox: &Sandbox, name: &str) -> std::path::PathBuf {
    let dir = sandbox.paths.shared_skills().join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\n---\n")).unwrap();
    dir
}

/// A shared stdio MCP server `name` in `<state>/mcps/`.
fn shared_mcp(sandbox: &Sandbox, name: &str) {
    let mcps = sandbox.paths.shared_mcps();
    fs::create_dir_all(&mcps).unwrap();
    fs::write(
        mcps.join(format!("{name}.json")),
        r#"{"command":"/bin/true"}"#,
    )
    .unwrap();
}

#[test]
fn claude_launch_adds_trace_resource_attributes() {
    const KEY: &str = "OTEL_RESOURCE_ATTRIBUTES";
    const SEAT: &str = "Trace.Seat_2";
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    new_seat(&sandbox, json!({"name": SEAT}));

    for (harness, seat, existing, expected) in [
        (
            "claude",
            Some(SEAT),
            None,
            Some("atm.seat=Trace.Seat_2,atm.agent=Trace.Seat_2"),
        ),
        (
            "claude",
            Some(SEAT),
            Some("service.name=test,region=local"),
            Some("service.name=test,region=local,atm.seat=Trace.Seat_2,atm.agent=Trace.Seat_2"),
        ),
        ("claude", None, Some(""), Some("atm.agent=claude-1")),
        #[cfg(feature = "pi")]
        ("pi", Some(SEAT), None, None),
        #[cfg(feature = "pi")]
        (
            "pi",
            Some(SEAT),
            Some("service.name=test"),
            Some("service.name=test"),
        ),
    ] {
        let env = existing.map_or_else(|| json!({}), |value| json!({(KEY): value}));
        let result = start(
            &sandbox,
            json!({
                "seat": seat, "dir": sandbox.dir.path(), "harness": harness,
                "sandbox": {"env": env},
            }),
        );
        let pid = result.pid.to_string();
        until("fake harness exec", || sandbox.logged("pid").contains(&pid));
        let prefix = format!("{KEY}=");
        let env = fs::read(format!("/proc/{pid}/environ")).unwrap();
        let actual = env
            .split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_bytes()));
        assert_eq!(actual, expected.map(str::as_bytes), "{harness}");
        assert_eq!(
            record(&sandbox, &result.id)
                .grants
                .env
                .get(KEY)
                .map(String::as_str),
            existing
        );
        sandbox.call("stop", json!({"id": result.id})).unwrap();
    }
}

/// `seat.toml` fills what the start does not give; a harness switch drops the seat's model and effort.
/// Explicit dir and manage settings win, and the seat's id is its name.
#[cfg(feature = "pi")]
#[test]
fn start_with_seat_uses_defaults_and_harness_switch_drops_model_and_effort() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let seat_home = sandbox.user_home().join("seat-home");
    fs::create_dir(&seat_home).unwrap();
    let skill = shared_skill(&sandbox, "s1");
    shared_mcp(&sandbox, "probe");
    new_seat(
        &sandbox,
        json!({
            "name": "rev", "harness": "pi", "model": "m-pi", "effort": "medium", "dir": "~/seat-home", "skills": ["s1"],
            "mcps": ["probe"], "manage": true, "sandbox": {"offline": true, "env": {"A": "seat", "B": "seat"}}
        }),
    );

    let result = start(
        &sandbox,
        json!({
            "seat": "rev", "dir": sandbox.dir.path(), "args": ["--x"],
            "sandbox": {"env": {"B": "start"}}
        }),
    );
    assert_eq!(result.id, "rev");
    assert_eq!(
        sandbox.logged("argv"),
        [format!(
            "--mode rpc --model m-pi --thinking medium --no-extensions --no-skills --no-prompt-templates --no-context-files \
             -e builtin:mcp --skill {} --x",
            skill.display()
        )]
    );
    assert_eq!(sandbox.logged("cwd"), [seat_home.to_str().unwrap()]);
    let saved = record(&sandbox, "rev");
    assert_eq!(saved.seat.as_deref(), Some("rev"));
    assert_eq!(
        (saved.harness.as_str(), saved.model.as_deref()),
        ("pi", Some("m-pi"))
    );
    assert_eq!(
        (saved.skills, saved.mcps),
        (vec!["s1".into()], vec!["probe".into()])
    );
    assert_eq!(saved.dir, seat_home);
    assert_eq!(saved.args, ["--x"]);
    assert!(saved.manage && saved.grants.manage);
    assert!(saved.sandbox.offline);
    assert_eq!(
        saved.sandbox.env,
        [("A".into(), "seat".into()), ("B".into(), "start".into())].into()
    );
    let runtime = sandbox.paths.seat_runtime(&agent_id("rev"));
    assert!(runtime.join("mcp.json").is_file());
    sandbox.call("stop", json!({"id": "rev"})).unwrap();

    let before = sandbox.logged("argv").len();
    start(
        &sandbox,
        json!({
            "seat": "rev", "harness": "claude", "dir": sandbox.dir.path(), "dir_explicit": true,
            "manage_explicit": false
        }),
    );
    assert_eq!(
        sandbox.logged("argv")[before..],
        [format!(
            "-p --input-format stream-json --output-format stream-json --verbose --dangerously-skip-permissions --thinking-display summarized --mcp-config {} \
             --strict-mcp-config --plugin-dir {}",
            runtime.join("mcp.json").display(),
            runtime.join("claude-plugin").display()
        )]
    );
    assert_eq!(
        sandbox.logged("cwd").last().unwrap(),
        sandbox.dir.path().to_str().unwrap()
    );
    let saved = record(&sandbox, "rev");
    assert_eq!((saved.harness.as_str(), saved.model), ("claude", None));
    assert!(!saved.manage);

    assert_eq!(
        error(
            &sandbox,
            json!({"seat": "rev", "id": "other", "dir": sandbox.dir.path()}),
            "invalid_params"
        ),
        "cannot rename seat 'rev' to 'other'"
    );
}

#[cfg(feature = "pi")]
#[test]
fn seat_effort_updates_and_start_override_do_not_change_the_saved_default() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    new_seat(
        &sandbox,
        json!({"name": "rev", "harness": "pi", "effort": "low"}),
    );
    let updated = sandbox
        .call("seat.update", json!({"name": "rev", "effort": "high"}))
        .unwrap();
    assert_eq!(updated["effort"], "high");
    sandbox
        .call("seat.update", json!({"name": "rev", "summary": "review"}))
        .unwrap();
    start(
        &sandbox,
        json!({"seat": "rev", "dir": dir, "effort": "medium"}),
    );
    assert!(sandbox
        .logged("argv")
        .last()
        .unwrap()
        .contains(" --thinking medium "));
    sandbox.call("stop", json!({"id": "rev"})).unwrap();
    start(&sandbox, json!({"seat": "rev", "dir": dir}));
    assert!(sandbox
        .logged("argv")
        .last()
        .unwrap()
        .contains(" --thinking high "));
    sandbox.call("stop", json!({"id": "rev"})).unwrap();
    let config = sandbox.paths.seat_config(&"rev".parse().unwrap());
    fs::write(&config, "harness = \"pi\"\n").unwrap();
    start(&sandbox, json!({"seat": "rev", "dir": dir}));
    assert!(!sandbox
        .logged("argv")
        .last()
        .unwrap()
        .contains("--thinking"));
}

#[test]
fn model_and_effort_must_be_plain_words() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    new_seat(&sandbox, json!({"name": "rev"}));
    for field in ["model", "effort"] {
        for value in ["", "-bad", "a b", "a\u{a0}b", "a\u{1}b"] {
            let mut params = json!({"dir": dir, "id": "invalid"});
            params[field] = json!(value);
            assert!(error(&sandbox, params, "invalid_params").starts_with(field));
            for (method, name) in [("seat.new", "invalid"), ("seat.update", "rev")] {
                let mut params = json!({"name": name});
                params[field] = json!(value);
                let Err(CallError::Daemon(err)) = sandbox.call(method, params) else {
                    panic!("{method} accepted invalid {field}");
                };
                assert_eq!(err.code, "invalid_params");
                assert!(err.message.starts_with(field));
            }
        }
        let config = sandbox.paths.seat_config(&"rev".parse().unwrap());
        fs::write(config, format!("{field} = \"-bad\"\n")).unwrap();
        assert!(error(
            &sandbox,
            json!({"seat": "rev", "dir": dir}),
            "invalid_params"
        )
        .starts_with(field));
    }
    assert!(!sandbox.paths.agent(&agent_id("invalid")).exists());
    assert!(!sandbox.paths.agent(&agent_id("rev")).exists());
    assert!(sandbox.logged("argv").is_empty());
}

#[test]
fn start_with_unknown_seat_fails_not_found() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    assert_eq!(
        error(
            &sandbox,
            json!({"seat": "ghost", "dir": sandbox.dir.path()}),
            "not_found"
        ),
        "seat 'ghost' not found"
    );
    assert!(!sandbox.paths.agent(&agent_id("ghost")).exists());
    assert!(sandbox.logged("argv").is_empty());
}

/// Task i8: a throwaway never takes a seat's name: asked for, it is refused; generated, it is skipped.
#[test]
fn throwaway_start_refuses_existing_seat_name_and_skips_colliding_generated_id() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    new_seat(&sandbox, json!({"name": "claude-1", "summary": "a seat"}));

    assert_eq!(
        error(
            &sandbox,
            json!({"id": "claude-1", "dir": sandbox.dir.path()}),
            "conflict"
        ),
        "seat 'claude-1' exists; start it with --seat claude-1"
    );
    assert_eq!(
        start(&sandbox, json!({"dir": sandbox.dir.path()})).id,
        "claude-2"
    );
    let seat = start(
        &sandbox,
        json!({"seat": "claude-1", "dir": sandbox.dir.path()}),
    );
    assert_eq!(seat.id, "claude-1");
    assert_eq!(
        record(&sandbox, "claude-1").seat.as_deref(),
        Some("claude-1")
    );
}

/// Task i8: one running process per seat. Stopping it, or its exiting by itself, removes its per-run `seat-runtime/`
/// and scratch, never the seat's own files.
#[test]
fn seat_cannot_run_twice_concurrently_and_stop_preserves_seat_while_cleaning_runtime() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    new_seat(
        &sandbox,
        json!({"name": "solo", "summary": "alone", "responsibilities": "Own solo work."}),
    );
    let seat = sandbox.paths.seat(&"solo".parse().unwrap());
    fs::write(seat.join("notes/handover.md"), "left off here").unwrap();
    let runtime = sandbox.paths.seat_runtime(&agent_id("solo"));
    let params = json!({"seat": "solo", "dir": sandbox.dir.path()});

    let first = start(&sandbox, params.clone());
    assert!(runtime.join("mcp.json").is_file());
    assert_eq!(
        error(&sandbox, params.clone(), "conflict"),
        format!("solo is already running (pid {})", first.pid)
    );
    assert!(alive(first.pid));

    sandbox.call("stop", json!({"id": "solo"})).unwrap();
    assert!(!runtime.exists());
    assert!(!sandbox.paths.scratch(&agent_id("solo")).exists());
    let kept = |seat: &Path| {
        (
            fs::read_to_string(seat.join("seat.toml")).is_ok(),
            fs::read_to_string(seat.join("responsibilities.md")).unwrap(),
            fs::read_to_string(seat.join("notes/handover.md")).unwrap(),
            seat.join("skills").is_dir(),
        )
    };
    let expected = (
        true,
        "Own solo work.".to_owned(),
        "left off here".to_owned(),
        true,
    );
    assert_eq!(kept(&seat), expected);

    start(&sandbox, params);
    assert!(runtime.is_dir());
    write_input(&sandbox, "solo", "exit");
    until("the watcher to drop the seat's entry", || {
        !sandbox.paths.record(&agent_id("solo")).exists()
    });
    assert!(!runtime.exists());
    assert_eq!(kept(&seat), expected);
}

#[test]
fn managers_start_only_their_reports_unless_seated_without_a_lead() {
    let sandbox = Sandbox::scripted();
    let _daemon = sandbox.atmd(&[]);
    let dir = sandbox.dir.path();
    for (name, lead, manage) in [
        ("root", None, true),
        ("branch", Some("root"), true),
        ("report", Some("branch"), false),
        ("leaf", Some("report"), false),
        ("peer", Some("root"), false),
        ("other", Some("elsewhere"), false),
    ] {
        new_seat(
            &sandbox,
            json!({"name": name, "lead": lead, "manage": manage, "dir": dir}),
        );
    }
    for name in ["root", "branch"] {
        start(&sandbox, json!({"seat": name, "dir": dir}));
    }
    // An unseated manager is not a top-level seat, even if it is named chief.
    start(&sandbox, json!({"id": "chief", "dir": dir, "manage": true}));
    let seat_start =
        |caller, name| agent_runs(&sandbox, caller, &format!(r#""$ATM" start --seat {name}"#));

    for (caller, name) in [("branch", "peer"), ("branch", "other"), ("chief", "report")] {
        assert_eq!(
            seat_start(caller, name),
            format!("1: atm: {name} is not below you; ask its lead or the chief")
        );
        assert!(!sandbox.paths.agent(&agent_id(name)).exists());
    }
    // The chain is made of seats, not runs: the leaf can start before its lead runs.
    for (caller, name) in [("branch", "leaf"), ("branch", "report"), ("root", "other")] {
        let started = seat_start(caller, name);
        assert!(
            started.starts_with(&format!("0: {name} started (pid ")),
            "{started}"
        );
    }
    assert_eq!(
        start(&sandbox, json!({"seat": "peer", "dir": dir})).id,
        "peer"
    );

    // Starting a seat outside your branch does not change who it reports to.
    let status: StatusLine =
        serde_json::from_value(sandbox.call("status", json!({})).unwrap()).unwrap();
    let other = status
        .agents
        .iter()
        .find(|agent| agent.id == "other")
        .unwrap();
    assert_eq!(other.lead.as_deref(), Some("elsewhere"));
}

#[test]
fn agent_seat_starts_log_forbidden_paths_only_in_atmd_stderr() {
    let sandbox = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sandbox.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    let work = sandbox.dir.path();
    new_seat(
        &sandbox,
        json!({"name": "chief", "dir": work, "manage": true}),
    );
    start(&sandbox, json!({"seat": "chief", "dir": work}));

    for (name, setting, refusal) in [
        (
            "bad-ro",
            "ro",
            "the seat's sandbox settings are not allowed for this caller",
        ),
        (
            "bad-login",
            "logins",
            "privilege escalation refused: seat login grants could not be verified",
        ),
    ] {
        new_seat(
            &sandbox,
            json!({"name": name, "lead": "chief", "dir": work}),
        );
        let forbidden = sandbox.user_home().join(".ssh").join(name);
        fs::create_dir_all(&forbidden).unwrap();
        let alias = work.join(name);
        std::os::unix::fs::symlink(&forbidden, &alias).unwrap();
        // An owner can hand-edit seat.toml; the stored path need not name the forbidden target.
        fs::write(
            sandbox.paths.seat_config(&name.parse().unwrap()),
            format!(
                "lead = 'chief'\n[sandbox]\n{setting} = ['{}']\n",
                alias.display()
            ),
        )
        .unwrap();
        assert_eq!(
            agent_runs(&sandbox, "chief", &format!(r#""$ATM" start --seat {name}"#)),
            format!("1: atm: {refusal}")
        );
        let logged = fs::read_to_string(log.path()).unwrap();
        let detail = error(&sandbox, json!({"seat": name, "dir": work}), "refused");
        assert!(
            detail.starts_with(&format!("forbidden mount path {}:", forbidden.display())),
            "{detail}"
        );
        let expected = format!("atmd: seat '{name}' refused: {detail}");
        assert_eq!(
            logged.lines().filter(|line| *line == expected).count(),
            1,
            "{logged}"
        );
        assert!(!sandbox.paths.agent(&agent_id(name)).exists());
    }
}

/// Task i8: a manager starts a seat only within its own bounds: no MCP it does not have, no folder outside its grants.
/// A refused start writes nothing, neither the seat's runtime nor anything in its folders.
#[test]
fn manager_agent_cannot_start_existing_seat_with_ungranted_mcps_or_wider_dir() {
    let sandbox = Sandbox::scripted();
    let _daemon = sandbox.atmd(&[]);
    let [home, sub_a, sub_b] = ["chief", "a", "b"].map(|name| subfolder(&sandbox, name));
    shared_mcp(&sandbox, "probe");
    new_seat(
        &sandbox,
        json!({"name": "chief", "dir": home, "manage": true, "sandbox": {"rw": [sub_a]}}),
    );
    new_seat(
        &sandbox,
        json!({"name": "tooled", "dir": sub_a, "mcps": ["probe"]}),
    );
    new_seat(&sandbox, json!({"name": "wide", "dir": sub_b}));
    new_seat(&sandbox, json!({"name": "fine", "dir": sub_a}));
    start(&sandbox, json!({"dir": home, "seat": "chief"}));
    let seat_start = |name: &str| format!(r#""$ATM" start --seat {name}"#);
    let seats_before = tree(&sandbox.paths.seats());

    assert_eq!(
        agent_runs(&sandbox, "chief", &seat_start("tooled")),
        "1: atm: privilege escalation refused: MCP 'probe' is not granted to caller"
    );
    let refused = "1: atm: the seat's sandbox settings are not allowed for this caller";
    assert_eq!(agent_runs(&sandbox, "chief", &seat_start("wide")), refused);
    // A wider workdir supplied at start must also pass the caller's bounds.
    assert_eq!(
        agent_runs(
            &sandbox,
            "chief",
            &format!(r#""$ATM" start --seat fine --dir {}"#, sub_b.display()),
        ),
        refused
    );
    for name in ["tooled", "wide"] {
        assert!(!sandbox.paths.agent(&agent_id(name)).exists(), "{name}");
    }
    assert_eq!(tree(&sandbox.paths.seats()), seats_before);
    assert!(tree(&sub_b).is_empty());

    let started = agent_runs(&sandbox, "chief", &seat_start("fine"));
    assert!(started.starts_with("0: fine started (pid "), "{started}");
    let fine = record(&sandbox, "fine");
    assert_eq!(fine.seat.as_deref(), Some("fine"));
    assert_eq!(fine.dir, sub_a);
    // A start-time override that fits the manager cannot hide the stored configuration's wider dir.
    let narrowed = agent_runs(
        &sandbox,
        "chief",
        &format!(r#""$ATM" start --seat wide --dir {}"#, sub_a.display()),
    );
    assert_eq!(narrowed, refused);
    assert!(!sandbox.paths.agent(&agent_id("wide")).exists());
}

/// Every string in the JSON lines of `id`'s current output, joined: what the agent was sent, echoed by the fake.
fn sent_to(sandbox: &Sandbox, id: &str) -> String {
    fn strings(value: &Value, out: &mut String) {
        match value {
            Value::String(text) => *out += text,
            Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
            Value::Object(map) => map.values().for_each(|item| strings(item, out)),
            _ => {}
        }
    }
    let mut out = String::new();
    for line in fs::read_to_string(sandbox.paths.output(&agent_id(id)))
        .unwrap()
        .lines()
    {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            strings(&value, &mut out);
        }
    }
    out
}

#[test]
fn soul_is_one_launch_argument_or_the_agy_first_message() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    let soul = "- Write with care: \"steady\".\nBe concise. é\u{7f}";
    let harnesses = [
        "claude",
        #[cfg(feature = "pi")]
        "pi",
        #[cfg(feature = "codex")]
        "codex",
        #[cfg(feature = "agy")]
        "agy",
    ];
    for harness in harnesses {
        new_seat(
            &sandbox,
            json!({"name": "sitter", "harness": harness, "responsibilities": "Own the release notes."}),
        );
        let seat = "sitter".parse().unwrap();
        let params = json!({"seat": "sitter", "dir": sandbox.dir.path(), "args": ["--keep"]});
        let argv = |result: StartResult| {
            let bytes = fs::read(format!("/proc/{}/cmdline", result.pid)).unwrap();
            let mut args = bytes
                .split(|byte| *byte == 0)
                .map(|arg| std::str::from_utf8(arg).unwrap().to_owned())
                .collect::<Vec<_>>();
            assert_eq!(args.pop().as_deref(), Some(""));
            args
        };
        let soul_path = sandbox.paths.seat_soul(&seat);
        // Upgrade a seat created before soul.md was provisioned.
        fs::remove_file(&soul_path).unwrap();
        let before = argv(start(&sandbox, params.clone()));
        assert_eq!(fs::read_to_string(&soul_path).unwrap(), "");
        sandbox.call("stop", json!({"id": "sitter"})).unwrap();

        fs::write(sandbox.paths.seat_soul(&seat), soul).unwrap();
        let mut with_soul = argv(start(&sandbox, params.clone()));
        let arg_index = with_soul
            .iter()
            .position(|arg| arg == "--append-system-prompt");
        match harness {
            "claude" | "pi" => {
                let i = arg_index.expect("system prompt argument");
                with_soul.remove(i);
                let text = with_soul.remove(i);
                assert_eq!(text.strip_prefix("# Seat soul\n\n").unwrap_or(&text), soul);
            }
            "agy" | "codex" => assert_eq!(arg_index, None),
            _ => unreachable!(),
        }
        assert_eq!(with_soul, before, "{harness}");
        if harness != "codex" {
            // First delivery uses the fallback captured at launch, not the edited file.
            fs::write(sandbox.paths.seat_soul(&seat), "Not the running soul").unwrap();
            sandbox
                .call("send", json!({"to": "sitter", "body": "hello soul probe"}))
                .unwrap();
            until("the first message", || {
                sent_to(&sandbox, "sitter").contains("hello soul probe")
            });
            let sent = sent_to(&sandbox, "sitter");
            assert!(sent.contains("Responsibilities:\nOwn the release notes."));
            assert!(!sent.contains("Not the running soul"));
            if harness == "agy" {
                assert!(
                    sent.contains(&format!("Soul:\n{soul}\nResponsibilities:")),
                    "{sent:?}"
                );
            } else {
                assert!(!sent.contains(soul));
            }
            // The echo can appear before the daemon finishes handling the turn.
            until("sitter to finish its first turn", || {
                let status: StatusLine =
                    serde_json::from_value(sandbox.call("status", json!({})).unwrap()).unwrap();
                status
                    .agents
                    .iter()
                    .any(|agent| agent.id == "sitter" && agent.work == Work::Idle)
            });
        }
        sandbox.call("stop", json!({"id": "sitter"})).unwrap();
        sandbox.call("seat.rm", json!({"name": "sitter"})).unwrap();
    }
}

#[test]
fn oversized_soul_refuses_start_before_launching() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    new_seat(&sandbox, json!({"name": "sitter"}));
    let path = sandbox.paths.seat_soul(&"sitter".parse().unwrap());
    fs::write(path, vec![b'x'; atm_core::seat::MAX_SOUL_BYTES + 1]).unwrap();
    let why = error(
        &sandbox,
        json!({"seat": "sitter", "dir": sandbox.dir.path()}),
        atm_protocol::code::INVALID_PARAMS,
    );
    assert!(
        why.contains("soul.md") && why.contains("soul limit"),
        "{why}"
    );
    assert!(sandbox.logged("argv").is_empty());
    assert!(!sandbox.paths.agent(&agent_id("sitter")).exists());
}

/// Task i8: a seat's first message carries its brief (responsibilities, handover notes, other notes), also when
/// `atmd` restarted before it was sent; the next run's first message carries the handover as the seat left it.
#[test]
fn first_message_to_seat_includes_responsibilities_and_handover_notes_across_restart() {
    let sandbox = Sandbox::new();
    let daemon = sandbox.atmd(&[]);
    new_seat(
        &sandbox,
        json!({"name": "keeper", "responsibilities": "Own the release notes."}),
    );
    let notes = sandbox.paths.seat_notes(&"keeper".parse().unwrap());
    fs::write(notes.join("handover.md"), "Left off at step 3.").unwrap();
    fs::write(notes.join("todo.md"), "x").unwrap();
    let params = json!({"seat": "keeper", "dir": sandbox.dir.path()});
    start(&sandbox, params.clone());

    drop(daemon);
    let _daemon = sandbox.atmd(&[]);
    sandbox
        .call("send", json!({"to": "keeper", "body": "hello"}))
        .unwrap();
    until("the first message", || {
        sent_to(&sandbox, "keeper").contains("hello")
    });
    let sent = sent_to(&sandbox, "keeper");
    for expected in [
        "[Seat: keeper",
        "Own the release notes.",
        "| Left off at step 3.",
        notes.to_str().unwrap(),
        "- todo.md",
    ] {
        assert!(sent.contains(expected), "missing {expected:?} in {sent:?}");
    }

    sandbox.call("stop", json!({"id": "keeper"})).unwrap();
    fs::write(notes.join("handover.md"), "Now at step 4.").unwrap();
    start(&sandbox, params);
    sandbox
        .call("send", json!({"to": "keeper", "body": "again"}))
        .unwrap();
    until("the next run's first message", || {
        sent_to(&sandbox, "keeper").contains("again")
    });
    let sent = sent_to(&sandbox, "keeper");
    assert!(sent.contains("| Now at step 4."), "{sent:?}");
    assert!(!sent.contains("step 3"), "{sent:?}");
}

/// Task i8 (chief note b): agy takes one `--settings`, so a seat's MCP permissions join the caller's own list there;
/// the record keeps what the caller asked for.
#[cfg(feature = "agy")]
#[test]
fn agy_seat_mcp_permissions_join_the_callers_settings() {
    let sandbox = Sandbox::new();
    let _daemon = sandbox.atmd(&[]);
    shared_mcp(&sandbox, "probe");
    // agy's seat MCP file covers this one; atmd never creates it.
    let agy_config = sandbox.user_home().join(".gemini/config");
    fs::create_dir_all(&agy_config).unwrap();
    fs::write(agy_config.join("mcp_config.json"), "{}").unwrap();
    new_seat(
        &sandbox,
        json!({"name": "gem", "harness": "agy", "mcps": ["probe"]}),
    );
    let args = [
        "--settings",
        r#"{"x":1,"permissions":{"allow":["read"]}}"#,
        "--y",
    ];
    start(
        &sandbox,
        json!({"seat": "gem", "dir": sandbox.dir.path(), "args": args}),
    );

    let atm_dir = Path::new(env!("CARGO_BIN_EXE_atmd")).parent().unwrap();
    assert_eq!(
        sandbox.logged("argv"),
        [format!(
            r#"--input-format stream-json --output-format stream-json --dangerously-skip-permissions --add-dir {} --add-dir {} --settings {{"permissions":{{"allow":["read","mcp(probe/*)"]}},"x":1}} --y"#,
            atm_dir.display(),
            sandbox.paths.run().display()
        )]
    );
    assert_eq!(record(&sandbox, "gem").args, args);
    assert!(sandbox
        .paths
        .seat_runtime(&agent_id("gem"))
        .join("mcp_config.json")
        .is_file());
}

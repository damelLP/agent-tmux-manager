//! Exercise the daemon's provider choice with private state and fake harnesses.

#![allow(clippy::indexing_slicing, clippy::panic, clippy::unwrap_used)]

mod support;

use atm_cli::client::{self, CallError};
use atm_core::{address::Address, registry::Record};
use atm_protocol::{Answer, HistoryLine, Sent};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use support::{agent_id, Sandbox};

const WAIT: Duration = Duration::from_secs(40);
const UNBOXED: &str = "UNBOXED (sandbox = none)";

fn config(sb: &Sandbox, text: &str) {
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(sb.paths.config(), text).unwrap();
}

fn success(sb: &Sandbox, args: &[&str]) -> String {
    let out = sb.atm(args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn record(sb: &Sandbox, id: &str) -> Record {
    serde_json::from_slice(&fs::read(sb.paths.record(&agent_id(id))).unwrap()).unwrap()
}

#[test]
fn absent_setting_uses_bwrap() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    assert!(sb
        .call(
            "start",
            json!({
                "id": "worker", "dir": sb.dir.path(), "sandbox": {"provider": "none"}
            })
        )
        .is_err());
    success(&sb, &["start", "worker"]);
    assert!(!record(&sb, "worker").unboxed);
    assert_eq!(sb.logged("boxed").len(), 1);
    assert!(!success(&sb, &["list"]).contains("UNBOXED"));
    success(&sb, &["stop", "worker"]);
}

#[test]
fn missing_or_broken_bwrap_never_launches_the_harness() {
    let sb = Sandbox::new();
    config(&sb, "[channels]\n");
    let bwrap = sb.dir.path().join("broken-bwrap");
    for present in [false, true] {
        if present {
            fs::write(&bwrap, "#!/bin/sh\necho broken-bwrap >&2\nexit 1\n").unwrap();
            fs::set_permissions(&bwrap, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _daemon = sb.atmd(&[("ATM_CORE_BWRAP", bwrap.to_str().unwrap())]);
        let Err(CallError::Daemon(e)) =
            sb.call("start", json!({"id": "worker", "dir": sb.dir.path()}))
        else {
            panic!("a broken box started an agent");
        };
        if present {
            assert!(e.message.contains("exited at once"), "{e:?}");
            assert!(fs::read_to_string(sb.paths.output(&agent_id("worker")))
                .unwrap()
                .contains("broken-bwrap"));
        } else {
            assert!(e.message.contains("broken-bwrap"), "{e:?}");
        }
        assert!(!sb.log.exists());
        assert!(!sb.paths.record(&agent_id("worker")).exists());
    }
}

fn refused_config(text: &str) -> String {
    let sb = Sandbox::new();
    config(&sb, text);
    // If the daemon regresses and ignores the error, it still can't listen and hang this test.
    fs::create_dir_all(sb.paths.socket()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_atmd"))
        .env_clear()
        .env("ATM_CORE_HOME", &sb.paths.root)
        .env("HOME", sb.user_home())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.contains(UNBOXED), "{stderr}");
    stderr
}

#[test]
fn invalid_provider_refuses_daemon_start() {
    let stderr = refused_config("[sandbox]\nprovider = 'missing'\n");
    assert!(stderr.contains("expected sandbox.provider"), "{stderr}");
}

#[test]
fn invalid_toml_refuses_daemon_start_without_blaming_the_provider() {
    let stderr = refused_config("[sandbox]\nprovider = 'none'\n[web]\ntoken = 'unterminated\n");
    assert!(
        stderr.contains("config.toml is not valid TOML at byte "),
        "{stderr}"
    );
    assert!(!stderr.contains("sandbox.provider"), "{stderr}");
    assert!(!stderr.contains("unterminated"), "{stderr}");
}

#[test]
fn all_adapters_start_with_none() {
    let sb = Sandbox::new();
    config(&sb, "[sandbox]\nprovider = 'none'\n");
    let absent = sb.dir.path().join("missing-bwrap");
    let _daemon = sb.atmd(&[("ATM_CORE_BWRAP", absent.to_str().unwrap())]);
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
        let out = sb.atm(&["start", "worker", "--harness", harness]);
        assert!(
            out.status.success(),
            "{harness}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("no login selection, rollover, or seat skill/MCP injection"));
        let run = record(&sb, "worker");
        assert!(run.unboxed);
        assert_eq!(run.harness, harness);
        assert!(run.grants.active_login.is_none());
        success(&sb, &["stop", "worker"]);
    }
    assert_eq!(sb.logged("argv").len(), harnesses.len());
    assert!(sb.logged("boxed").is_empty());
}

/// Nothing atmd runs under `none` needs bwrap, a scheduled check included: it runs as a plain
/// command in the seat's folder, with `~` read as the daemon's home as for a start.
#[test]
fn none_runs_a_scheduled_check_without_bwrap() {
    let sb = Sandbox::new();
    config(&sb, "[sandbox]\nprovider = 'none'\n");
    let work = sb.user_home().join("work");
    fs::create_dir_all(&work).unwrap();
    let absent = sb.dir.path().join("missing-bwrap");
    let _daemon = sb.atmd(&[
        ("ATM_CORE_BWRAP", absent.to_str().unwrap()),
        ("ATM_CORE_REPEAT_FLOOR_MS", "1000"),
    ]);
    sb.call("seat.new", json!({"name": "checker", "dir": "~/work"}))
        .unwrap();
    let add = [
        "schedule",
        "add",
        "--every",
        "1s",
        "--check",
        "touch checked",
    ];
    success(
        &sb,
        &[add.as_slice(), &["checker", "must not wake"]].concat(),
    );

    // Wait for the check's verdict, whichever it is: quiet, or due with the result to report.
    let diary = sb.paths.root.join("schedules.json");
    let end = Instant::now() + WAIT;
    let (status, diary) = loop {
        let diary: Value = serde_json::from_slice(&fs::read(&diary).unwrap()).unwrap();
        let status = diary["schedules"][0]["occurrence"]["status"]["kind"].clone();
        if !status.is_null() && status != "checking" {
            break (status, diary);
        }
        assert!(Instant::now() < end, "the check never ran: {diary}");
        thread::sleep(Duration::from_millis(20));
    };
    let log = fs::read_to_string(sb.paths.log()).unwrap_or_default();
    assert_eq!(status, "quiet", "{diary}\n{log}");
    assert!(work.join("checked").is_file());
    assert!(!sb.paths.record(&agent_id("checker")).exists());
}

/// A turn proves the caller's identity using actual atm processes descended from the launcher.
/// Finish with a harness reply as well as sending a separate message through the CLI.
const CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, subprocess, sys

def emit(kind, **fields):
    print(json.dumps(dict(type=kind, session_id='one', **fields)), flush=True)

for line in sys.stdin:
    value = json.loads(line)
    if value['type'] != 'user':
        continue
    text = value['message']['content']
    emit('command_lifecycle', state='started', command_uuid=value['uuid'])
    if text.endswith('> limit test'):
        emit('assistant', is_api_error_message=True, api_error='usage_limit_reached',
             api_error_params={'rate_limit_info': {'status': 'rejected', 'rateLimitType': 'five_hour'}})
        emit('result', is_error=True, subtype='success', api_error='usage_limit_reached')
        continue
    if text.endswith('> identity test'):
        atm = os.environ['TEST_ATM']
        me = subprocess.check_output([atm, 'me'], text=True)
        subprocess.run([atm, 'send', os.environ['TEST_OWNER'], 'sent by the seat'], check=True,
                       stdout=subprocess.DEVNULL)
        snapshot = dict(me=me, argv=sys.argv[1:], frame=text, cwd=os.getcwd(),
                        home=os.environ['HOME'], state=os.environ['ATM_CORE_HOME'],
                        login=os.environ['CLAUDE_CONFIG_DIR'], session=os.environ['TEST_SESSION'])
        result = json.dumps(snapshot)
    else:
        result = 'ready'
    emit('result', is_error=False, subtype='success', result=result)
"#;

fn next<T: serde::de::DeserializeOwned>(lines: &mut client::Lines) -> T {
    serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap()
}

fn ask(sb: &Sandbox, text: &str) -> (Sent, Answer) {
    let mut lines = client::open(
        &sb.paths.socket(),
        "send",
        json!({
            "to": "reviewer", "body": text, "wait": true
        }),
        WAIT,
    )
    .unwrap();
    (next(&mut lines), next(&mut lines))
}

#[test]
fn none_preserves_owner_environment_seat_identity_and_restart() {
    let sb = Sandbox::new();
    config(&sb, "[sandbox]\nprovider = 'none'\n");
    fs::write(sb.dir.path().join("bin/claude"), CLAUDE).unwrap();
    let owner_login = sb.user_home().join(".claude");
    let alternate = sb.user_home().join(".alternate");
    fs::create_dir(&alternate).unwrap();
    let atm = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut daemon = sb.atmd(&[
        ("CLAUDE_CONFIG_DIR", owner_login.to_str().unwrap()),
        ("TEST_SESSION", "owner environment"),
        ("TEST_ATM", atm.to_str().unwrap()),
        ("TEST_OWNER", &owner),
    ]);
    assert_eq!(success(&sb, &["list"]).trim(), UNBOXED);
    assert!(success(&sb, &["me"]).starts_with(&owner));
    assert!(success(&sb, &["me"]).contains("sandbox: none (machine setting)"));

    let skill = sb.paths.shared_skills().join("test-skill");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "# A seat skill\n").unwrap();
    let mcps = sb.paths.shared_mcps();
    fs::create_dir_all(&mcps).unwrap();
    fs::write(mcps.join("tool.json"), r#"{"command":"/bin/true"}"#).unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "reviewer", "dir": sb.dir.path(), "soul": "Seat soul test",
            "skills": ["test-skill"], "mcps": ["tool"],
            "sandbox": {"logins": [alternate], "ro": [sb.dir.path().join("missing")],
                        "offline": true, "env": {"TEST_SESSION": "seat environment"}}
        }),
    )
    .unwrap();
    assert!(success(&sb, &["seat", "show", "reviewer"]).contains("sandbox: none (machine setting)"));
    success(&sb, &["start", "--seat", "reviewer"]);
    let run = record(&sb, "reviewer");
    assert!(run.unboxed);
    assert!(run.skills.is_empty() && run.mcps.is_empty());
    assert!(run.grants.active_login.is_none() && run.grants.logins.is_none());
    assert!(!sb.paths.seat_runtime(&run.id).exists());
    assert!(!sb.paths.scratch(&run.id).exists());

    let (sent, answer) = ask(&sb, "identity test");
    let reply = answer.reply.unwrap();
    assert_eq!(reply.from, Address::Agent("reviewer".into()));
    assert_eq!(reply.reply_to, Some(sent.id));
    let probe: Value = serde_json::from_str(&reply.body).unwrap();
    let me = probe["me"].as_str().unwrap();
    assert!(me.starts_with("reviewer  running"), "{me}");
    assert!(me.contains("sandbox: none (machine setting)"));
    let notes = sb.paths.seat_notes(&"reviewer".parse().unwrap());
    assert!(me.contains(notes.to_str().unwrap()));
    assert!(probe["frame"]
        .as_str()
        .unwrap()
        .contains(notes.to_str().unwrap()));
    let args = probe["argv"].as_array().unwrap();
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--append-system-prompt", "Seat soul test"]));
    assert!(args
        .iter()
        .any(|arg| arg == "--dangerously-skip-permissions"));
    for flag in ["--mcp-config", "--strict-mcp-config", "--plugin-dir"] {
        assert!(!args.iter().any(|arg| arg == flag));
    }
    assert_eq!(probe["cwd"], json!(sb.dir.path()));
    assert_eq!(probe["home"], json!(sb.user_home()));
    assert_eq!(probe["state"], json!(sb.paths.root));
    assert_eq!(probe["login"], json!(owner_login));
    assert_eq!(probe["session"], "owner environment");

    let mut history =
        client::open(&sb.paths.socket(), "history", json!({"follow": true}), WAIT).unwrap();
    loop {
        let HistoryLine::Message(m) = next(&mut history) else {
            panic!("history ended");
        };
        if m.body == "sent by the seat" {
            assert_eq!(m.from, Address::Agent("reviewer".into()));
            assert_eq!(m.to.to_string(), owner);
            break;
        }
    }

    let (_, answer) = ask(&sb, "limit test");
    assert!(answer.reply.unwrap().body.contains("usage limit"));
    assert_eq!(record(&sb, "reviewer").launcher, run.launcher);

    // Config is read only at daemon startup; a seat restart still uses none after an edit.
    config(&sb, "[sandbox]\nprovider = 'bwrap'\n");
    success(&sb, &["restart", "reviewer"]);
    loop {
        let HistoryLine::Message(m) = next(&mut history) else {
            panic!("history ended");
        };
        if m.notice && m.body.starts_with("Fresh start:") {
            break;
        }
    }
    let restarted = record(&sb, "reviewer");
    assert_ne!(restarted.launcher, run.launcher);
    assert!(restarted.unboxed);
    let (_, answer) = ask(&sb, "hello again");
    assert_eq!(answer.reply.unwrap().body, "ready");
    success(&sb, &["stop", "reviewer"]);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let log = daemon.stderr();
    assert_eq!(log.matches(UNBOXED).count(), 1);
    assert_eq!(
        log.matches("seat skill/MCP injection skipped (sandbox = none)")
            .count(),
        2
    );
    assert!(sb.logged("boxed").is_empty());
}

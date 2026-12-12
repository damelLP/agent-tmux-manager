//! Daemon seat CRUD, discovery, `me`, and non-escalation checks (using `fake-bwrap`).

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client::{self, CallError};
use atm_core::message::Draft;
use atm_core::seat::{ListEntry, McpSource, SeatView, SkillSource};
use atm_protocol::{code, Answer, ListResult, MeResult, SeatRmResult, WireError};
use atmd::registry::Registry;
use atmd::seats::SeatStore;
use atmd::store::Store;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use support::Sandbox;

static NEXT_RPC: AtomicUsize = AtomicUsize::new(1);

const RPC_HELPER: &str = r#"
import os, socket, sys
with open(sys.argv[1], "rb") as f:
    req = f.read()
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(os.path.join(os.environ["ATM_CORE_HOME"], "run", "atmd.sock"))
sock.sendall(req)
buf = b""
while not buf.endswith(b"\n"):
    chunk = sock.recv(65536)
    if not chunk:
        break
    buf += chunk
with open(sys.argv[2], "wb") as f:
    f.write(buf)
"#;

fn person_address() -> String {
    let output = Command::new("id").arg("-un").output().unwrap();
    assert!(output.status.success());
    format!("@{}", String::from_utf8(output.stdout).unwrap().trim())
}

fn subfolder(sb: &Sandbox, name: &str) -> PathBuf {
    let path = sb.dir.path().join(name);
    fs::create_dir_all(&path).unwrap();
    path
}

fn write_skill(root: &Path, name: &str, body: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), body).unwrap();
}

fn write_mcp(root: &Path, name: &str, json_body: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join(format!("{name}.json")), json_body).unwrap();
}

fn install_rpc_helper(sb: &Sandbox) -> PathBuf {
    let path = sb.dir.path().join("rpc.py");
    if !path.exists() {
        fs::write(&path, RPC_HELPER).unwrap();
    }
    path
}

fn daemon_err(result: Result<Value, CallError>) -> WireError {
    match result {
        Err(CallError::Daemon(error)) => error,
        other => panic!("expected daemon error, got {other:?}"),
    }
}

fn parse_reply(raw: &str) -> Result<Value, WireError> {
    let response: Value = serde_json::from_str(raw.trim()).unwrap();
    if let Some(result) = response.get("result") {
        Ok(result.clone())
    } else if let Some(error) = response.get("error") {
        Err(serde_json::from_value(error.clone()).unwrap())
    } else {
        panic!("unexpected wire response: {raw}");
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Has a running scripted agent (started via `start`) make one raw JSON-RPC call to `atmd.sock`.
fn agent_call(
    sb: &Sandbox,
    agent_id: &str,
    method: &str,
    params: Value,
) -> Result<Value, WireError> {
    let helper = install_rpc_helper(sb);
    let seq = NEXT_RPC.fetch_add(1, Ordering::Relaxed);
    let req_path = sb.dir.path().join(format!("req-{seq}.json"));
    let resp_path = sb.dir.path().join(format!("resp-{seq}.json"));
    let line = format!(
        "{}\n",
        json!({"id": format!("r{seq}"), "method": method, "params": params})
    );
    fs::write(&req_path, line).unwrap();

    let body = format!(
        "run python3 {} {} {} ; say done",
        helper.display(),
        req_path.display(),
        resp_path.display()
    );
    // The turn's reply comes after the scripted command exits and its response file is closed.
    let wait = Duration::from_secs(40);
    let mut lines = client::open(
        &sb.paths.socket(),
        "send",
        json!({"to": agent_id, "body": body, "wait": true}),
        wait,
    )
    .unwrap();
    assert!(lines.next(Some(wait)).unwrap().is_some());
    let answer: Answer = serde_json::from_value(lines.next(Some(wait)).unwrap().unwrap()).unwrap();
    assert_eq!(answer.reply.unwrap().body, "done");
    let raw = fs::read_to_string(&resp_path).unwrap();
    parse_reply(&raw)
}

/// Has a directly-launched scripted agent (not attached to daemon routing) make one raw JSON-RPC call.
fn direct_agent_call(
    sb: &Sandbox,
    input_fifo: &Path,
    method: &str,
    params: Value,
) -> Result<Value, WireError> {
    let helper = install_rpc_helper(sb);
    let seq = NEXT_RPC.fetch_add(1, Ordering::Relaxed);
    let req_path = sb.dir.path().join(format!("req-{seq}.json"));
    let resp_path = sb.dir.path().join(format!("resp-{seq}.json"));
    let line = format!(
        "{}\n",
        json!({"id": format!("r{seq}"), "method": method, "params": params})
    );
    fs::write(&req_path, line).unwrap();

    let before = sb.logged("ran").len();
    let cmd = format!(
        "python3 {} {} {}",
        helper.display(),
        req_path.display(),
        resp_path.display()
    );
    let prompt = json!({
        "type": "user",
        "message": { "content": format!("run {cmd} ; say done") }
    });
    let mut input = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(input_fifo)
        .unwrap();
    writeln!(input, "{prompt}").unwrap();
    until(&cmd, || sb.logged("ran").len() > before);
    let raw = fs::read_to_string(&resp_path).unwrap();
    parse_reply(&raw)
}

#[test]
fn person_can_create_show_update_list_and_remove_seat() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    // Shared baseline skill, shared skill, shared MCP, and a message log entry that rm must keep.
    write_skill(&sb.paths.shared_skills(), "base-skill", "# base\n");
    write_skill(&sb.paths.shared_skills(), "review", "# review\n");
    fs::write(sb.paths.skill_defaults(), "skills = [\"base-skill\"]\n").unwrap();
    write_mcp(
        &sb.paths.shared_mcps(),
        "github",
        r#"{"command":"gh-mcp","args":["--ro"]}"#,
    );
    let store = Store::open(&sb.paths.root).unwrap();
    store
        .append(Draft {
            firing: None,
            sent_at: None,
            from: person_address().parse().unwrap(),
            to: "reviewer".parse().unwrap(),
            body: "keep this history".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap();

    let work = subfolder(&sb, "work");
    let created: SeatView = serde_json::from_value(
        sb.call(
            "seat.new",
            json!({
                "name": "reviewer",
                "summary": "Reviews PRs",
                "responsibilities": "Check correctness and tests.",
                "harness": "claude",
                "model": "claude-sonnet-5-5",
                "dir": work,
                "skills": ["review"],
                "mcps": ["github"],
                "manage": false,
                "sandbox": {"offline": true}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.name, "reviewer");
    assert!(!created.running);
    assert_eq!(created.summary, "Reviews PRs");
    assert_eq!(created.responsibilities, "Check correctness and tests.");
    assert_eq!(created.soul_bytes, None);
    assert_eq!(created.harness.as_deref(), Some("claude"));
    assert_eq!(created.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(created.dir.as_deref(), Some(work.as_path()));
    assert!(!created.manage);
    assert!(created.sandbox.offline);
    assert_eq!(created.skills.len(), 2);
    assert_eq!(created.skills[0].name, "base-skill");
    assert_eq!(created.skills[0].source, SkillSource::Baseline);
    assert_eq!(created.skills[1].name, "review");
    assert_eq!(created.skills[1].source, SkillSource::Shared);
    assert_eq!(created.mcps.len(), 1);
    assert_eq!(created.mcps[0].name, "github");
    assert_eq!(created.mcps[0].source, McpSource::Shared);

    // Duplicate create is a conflict.
    let dup = daemon_err(sb.call("seat.new", json!({"name": "reviewer"})));
    assert_eq!(dup.code, code::CONFLICT);

    // Write private notes and confirm `seat.show` omits them.
    fs::write(
        sb.paths
            .seat_notes(&"reviewer".parse().unwrap())
            .join("handover.md"),
        "PRIVATE_HANDOVER_SECRET",
    )
    .unwrap();
    fs::write(
        sb.paths
            .seat_notes(&"reviewer".parse().unwrap())
            .join("extra.md"),
        "EXTRA_NOTE_SECRET",
    )
    .unwrap();
    let soul = "PRIVATE_SOUL_SECRET 🪷";
    fs::write(sb.paths.seat_soul(&"reviewer".parse().unwrap()), soul).unwrap();
    let shown_raw = sb.call("seat.show", json!({"name": "reviewer"})).unwrap();
    let shown_text = shown_raw.to_string();
    assert!(!shown_text.contains("PRIVATE_SOUL_SECRET"));
    assert!(!shown_text.contains("PRIVATE_HANDOVER_SECRET"));
    assert!(!shown_text.contains("EXTRA_NOTE_SECRET"));
    assert!(!shown_text.contains("handover"));
    let shown: SeatView = serde_json::from_value(shown_raw).unwrap();
    assert_eq!(
        shown,
        SeatView {
            soul_bytes: Some(soul.len() as u64),
            ..created
        }
    );

    // Missing seat -> NOT_FOUND.
    let missing = daemon_err(sb.call("seat.show", json!({"name": "nobody"})));
    assert_eq!(missing.code, code::NOT_FOUND);

    // `list` (both `{}` and `null`) shows only running agents; `list --all` adds stopped seats.
    let empty_list: ListResult =
        serde_json::from_value(sb.call("list", json!({})).unwrap()).unwrap();
    assert!(empty_list.ids.is_empty() && empty_list.entries.is_empty());
    let null_list: ListResult =
        serde_json::from_value(sb.call("list", Value::Null).unwrap()).unwrap();
    assert!(null_list.ids.is_empty() && null_list.entries.is_empty());

    sb.call("start", json!({"id": "helper", "dir": work}))
        .unwrap();
    let running_only: ListResult =
        serde_json::from_value(sb.call("list", json!({})).unwrap()).unwrap();
    assert_eq!(running_only.ids, vec!["helper"]);
    assert_eq!(
        running_only.entries,
        vec![ListEntry {
            id: "helper".into(),
            running: true,
            seat: false,
            summary: String::new(),
        }]
    );

    // A corrupt seat.toml must never break `list --all`.
    fs::create_dir_all(sb.paths.seat(&"broken".parse().unwrap())).unwrap();
    fs::write(
        sb.paths.seat_config(&"broken".parse().unwrap()),
        "not valid toml {{",
    )
    .unwrap();
    let all: ListResult =
        serde_json::from_value(sb.call("list", json!({"all": true})).unwrap()).unwrap();
    assert_eq!(all.ids, vec!["broken", "helper", "reviewer"]);
    assert_eq!(
        all.entries,
        vec![
            ListEntry {
                id: "broken".into(),
                running: false,
                seat: true,
                summary: String::new(),
            },
            ListEntry {
                id: "helper".into(),
                running: true,
                seat: false,
                summary: String::new(),
            },
            ListEntry {
                id: "reviewer".into(),
                running: false,
                seat: true,
                summary: "Reviews PRs".into(),
            },
        ]
    );
    fs::remove_dir_all(sb.paths.seat(&"broken".parse().unwrap())).unwrap();

    // Update patches fields without disturbing private notes.
    let updated: SeatView = serde_json::from_value(
        sb.call(
            "seat.update",
            json!({
                "name": "reviewer",
                "summary": "Deep reviewer",
                "responsibilities": "Verify invariants.",
                "model": null,
                "skills": []
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(updated.summary, "Deep reviewer");
    assert_eq!(updated.responsibilities, "Verify invariants.");
    assert_eq!(updated.harness.as_deref(), Some("claude"));
    assert_eq!(updated.model, None);
    assert_eq!(updated.skills.len(), 1);
    assert_eq!(updated.skills[0].name, "base-skill");
    assert_eq!(
        fs::read_to_string(
            sb.paths
                .seat_notes(&"reviewer".parse().unwrap())
                .join("handover.md")
        )
        .unwrap(),
        "PRIVATE_HANDOVER_SECRET"
    );

    // Remove deletes the seat folder while keeping messages/log.jsonl intact.
    let rm: SeatRmResult =
        serde_json::from_value(sb.call("seat.rm", json!({"name": "reviewer"})).unwrap()).unwrap();
    assert_eq!(rm.name, "reviewer");
    assert!(rm.removed);
    assert!(!sb.paths.seat(&"reviewer".parse().unwrap()).exists());
    assert!(fs::read_to_string(sb.paths.log())
        .unwrap()
        .contains("keep this history"));

    let rm_again = daemon_err(sb.call("seat.rm", json!({"name": "reviewer"})));
    assert_eq!(rm_again.code, code::NOT_FOUND);
}

#[test]
fn me_redacts_secrets_added_after_launch_while_keeping_own_schedules() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let seat = "reviewer";
    sb.call("seat.new", json!({"name":seat, "dir":sb.dir.path()}))
        .unwrap();
    sb.call("start", json!({"seat":seat, "dir":sb.dir.path()}))
        .unwrap();
    sb.call(
        "schedule.add",
        json!({"seat":seat, "when":{"in":"1h"}, "text":"review task"}),
    )
    .unwrap();
    let visible = agent_call(&sb, seat, "me", json!({})).unwrap();
    assert_eq!(visible["schedules"][0]["text"], "review task");

    sb.call(
        "seat.update",
        json!({"name":seat, "sandbox":{"env":{"TOKEN":"new-secret"}}}),
    )
    .unwrap();
    let updated = agent_call(&sb, seat, "me", json!({})).unwrap();
    assert_eq!(updated["schedules"][0]["text"], "review task");
    assert_eq!(updated["view"]["sandbox"]["env"]["TOKEN"], "<hidden>");
}

#[test]
fn soul_updates_keep_the_inode_that_a_running_seat_edits() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let seat = "reviewer".parse().unwrap();
    let path = sb.paths.seat_soul(&seat);
    let oversized = "x".repeat(atm_core::seat::MAX_SOUL_BYTES + 1);
    let err = daemon_err(sb.call("seat.new", json!({"name": seat, "soul": oversized})));
    assert_eq!(err.code, code::INVALID_PARAMS);
    assert!(!sb.paths.seat(&seat).exists());

    let initial = "Be thorough and clear.\n";
    let created = sb
        .call("seat.new", json!({"name": seat, "soul": initial}))
        .unwrap();
    assert_eq!(created["soul_bytes"], initial.len());
    assert!(!created.to_string().contains(initial.trim()));
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    let first_inode = fs::metadata(&path).unwrap().ino();
    sb.call("start", json!({"seat": seat, "dir": sb.dir.path()}))
        .unwrap();
    sb.call("seat.update", json!({"name": seat, "summary": "Keep soul"}))
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    let updated = sb
        .call(
            "seat.update",
            json!({"name": seat, "soul": "Use short sentences."}),
        )
        .unwrap();
    assert_eq!(updated["soul_bytes"], "Use short sentences.".len());
    assert_eq!(fs::read_to_string(&path).unwrap(), "Use short sentences.");
    let invalid = daemon_err(sb.call("seat.update", json!({"name": seat, "soul": "a\0b"})));
    assert_eq!(invalid.code, code::INVALID_PARAMS);
    assert_eq!(fs::read_to_string(&path).unwrap(), "Use short sentences.");
    let cleared = sb
        .call("seat.update", json!({"name": seat, "soul": ""}))
        .unwrap();
    assert_eq!(cleared["soul_bytes"], Value::Null);
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    assert_eq!(fs::metadata(&path).unwrap().ino(), first_inode);
}

#[test]
fn me_returns_person_throwaway_or_seat_with_own_paths() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);

    // 1. Person caller.
    let me_person: MeResult = serde_json::from_value(sb.call("me", json!({})).unwrap()).unwrap();
    assert_eq!(
        me_person,
        MeResult::Person {
            address: person_address(),
            unboxed: false,
        }
    );

    // 2. Throwaway agent caller.
    let work = subfolder(&sb, "work");
    sb.call("start", json!({"id": "temp", "dir": work}))
        .unwrap();
    let me_agent: MeResult =
        serde_json::from_value(agent_call(&sb, "temp", "me", json!({})).unwrap()).unwrap();
    assert_eq!(
        me_agent,
        MeResult::Agent {
            id: "temp".into(),
            unboxed: false,
            context: None,
        }
    );

    // 3. Running seat caller (launched directly and tagged with record.seat so test stays valid after i8).
    sb.call(
        "seat.new",
        json!({
            "name": "reviewer",
            "summary": "Reviews code",
            "responsibilities": "Own code quality."
        }),
    )
    .unwrap();
    let mut rec = support::launch_scripted(&sb, "reviewer", "claude");
    rec.seat = Some("reviewer".parse().unwrap());
    Registry::new(sb.paths.clone()).put(&rec).unwrap();

    let me_seat: MeResult =
        serde_json::from_value(direct_agent_call(&sb, &rec.input, "me", json!({})).unwrap())
            .unwrap();
    match me_seat {
        MeResult::Seat {
            view,
            soul_path,
            notes_dir,
            handover_path,
            local_skills_dir,
            ..
        } => {
            assert_eq!(view.name, "reviewer");
            assert!(view.running);
            assert_eq!(view.summary, "Reviews code");
            assert_eq!(view.responsibilities, "Own code quality.");
            assert_eq!(
                soul_path,
                Some(sb.paths.seat_soul(&"reviewer".parse().unwrap()))
            );
            assert_eq!(notes_dir, sb.paths.seat_notes(&"reviewer".parse().unwrap()));
            assert_eq!(
                handover_path,
                sb.paths
                    .seat_notes(&"reviewer".parse().unwrap())
                    .join("handover.md")
            );
            assert_eq!(
                local_skills_dir,
                sb.paths.seat_skills(&"reviewer".parse().unwrap())
            );
        }
        other => panic!("expected MeResult::Seat, got {other:?}"),
    }

    // Running seat shows up in `list` with its summary and is not duplicated by `list --all`.
    let listed: ListResult =
        serde_json::from_value(sb.call("list", json!({"all": true})).unwrap()).unwrap();
    assert_eq!(listed.ids, vec!["reviewer", "temp"]);
    assert_eq!(
        listed.entries,
        vec![
            ListEntry {
                id: "reviewer".into(),
                running: true,
                seat: true,
                summary: "Reviews code".into(),
            },
            ListEntry {
                id: "temp".into(),
                running: true,
                seat: false,
                summary: String::new(),
            },
        ]
    );

    // Updating a running seat reflects `running: true` in the returned view.
    let updated: SeatView = serde_json::from_value(
        sb.call(
            "seat.update",
            json!({"name": "reviewer", "summary": "Updated while running"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(updated.running);
    assert_eq!(updated.summary, "Updated while running");
}

#[test]
fn person_sets_clears_and_shows_a_lead_without_a_running_agent() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let show = || sb.call("seat.show", json!({"name": "reviewer"})).unwrap();
    let saved = || fs::read_to_string(sb.paths.seat_config(&"reviewer".parse().unwrap())).unwrap();

    let created = sb
        .call(
            "seat.new",
            json!({"name": "reviewer", "summary": "Reviews PRs"}),
        )
        .unwrap();
    assert!(created.get("lead").is_none());
    assert!(show().get("lead").is_none());
    assert!(!saved().contains("lead ="));

    let updated = sb
        .call("seat.update", json!({"name": "reviewer", "lead": "absent"}))
        .unwrap();
    assert_eq!(updated["lead"], "absent");
    assert_eq!(show()["lead"], "absent");
    assert!(saved().contains("lead = \"absent\""));
    sb.call(
        "seat.update",
        json!({"name": "reviewer", "summary": "More review"}),
    )
    .unwrap();
    assert_eq!(show()["lead"], "absent");

    for (method, name, lead) in [
        ("seat.new", "self-led", "self-led"),
        ("seat.new", "bad-lead", "../chief"),
        ("seat.update", "reviewer", "reviewer"),
        ("seat.update", "reviewer", "@ada"),
    ] {
        let error = daemon_err(sb.call(method, json!({"name": name, "lead": lead})));
        assert_eq!(error.code, code::INVALID_PARAMS, "{method}: {error:?}");
    }
    assert!(!sb.paths.seat(&"self-led".parse().unwrap()).exists());
    assert!(!sb.paths.seat(&"bad-lead".parse().unwrap()).exists());
    assert_eq!(show()["lead"], "absent");

    let cleared = sb
        .call("seat.update", json!({"name": "reviewer", "lead": null}))
        .unwrap();
    assert!(cleared.get("lead").is_none());
    assert!(show().get("lead").is_none());
    assert!(!saved().contains("lead ="));

    let path = sb.paths.seat_config(&"reviewer".parse().unwrap());
    // An old hand-written seat loads without a lead; a self reference is invalid on disk too.
    fs::write(&path, "summary = \"Old seat\"\n").unwrap();
    assert!(show().get("lead").is_none());
    fs::write(&path, "lead = \"reviewer\"\n").unwrap();
    let error = daemon_err(sb.call("seat.show", json!({"name": "reviewer"})));
    assert_eq!(error.code, code::INVALID_PARAMS);
    assert!(
        error.message.contains("cannot be its own lead"),
        "{error:?}"
    );
}

#[test]
fn worker_agent_can_list_and_show_seats_but_is_refused_new_update_rm() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);

    sb.call(
        "seat.new",
        json!({
            "name": "reviewer",
            "summary": "Reviews PRs",
            "responsibilities": "Audit patches."
        }),
    )
    .unwrap();
    fs::write(
        sb.paths
            .seat_notes(&"reviewer".parse().unwrap())
            .join("handover.md"),
        "SECRET_NOTES_DO_NOT_SHOW",
    )
    .unwrap();

    let work = subfolder(&sb, "work");
    sb.call("start", json!({"id": "worker", "dir": work}))
        .unwrap();

    // Worker can list --all and seat.show.
    let listed: ListResult =
        serde_json::from_value(agent_call(&sb, "worker", "list", json!({"all": true})).unwrap())
            .unwrap();
    assert_eq!(listed.ids, vec!["reviewer", "worker"]);

    let shown = agent_call(&sb, "worker", "seat.show", json!({"name": "reviewer"})).unwrap();
    assert!(!shown.to_string().contains("SECRET_NOTES_DO_NOT_SHOW"));
    let view: SeatView = serde_json::from_value(shown).unwrap();
    assert_eq!(view.summary, "Reviews PRs");
    assert_eq!(view.responsibilities, "Audit patches.");

    // Worker is refused new, update, rm.
    for (method, params) in [
        ("seat.new", json!({"name": "other", "summary": "nope"})),
        ("seat.update", json!({"name": "reviewer", "lead": "worker"})),
        ("seat.rm", json!({"name": "reviewer"})),
    ] {
        let err = agent_call(&sb, "worker", method, params).unwrap_err();
        assert_eq!(err.code, code::REFUSED, "{method}: {err:?}");
        assert_eq!(err.message, "worker is not allowed to manage seats");
    }

    assert!(!sb.paths.seat(&"other".parse().unwrap()).exists());
    let still: SeatView =
        serde_json::from_value(sb.call("seat.show", json!({"name": "reviewer"})).unwrap()).unwrap();
    assert_eq!(still.summary, "Reviews PRs");
    assert!(still.lead.is_none());
}

#[test]
fn person_sets_and_clears_voice_and_reads_it_with_seat_show() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let run = |args: &[&str]| {
        let out = sb.atm(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let show_json = || {
        let output = run(&["seat", "show", "reviewer", "--json"]);
        assert_eq!(output.lines().count(), 1);
        assert!(output.ends_with('\n'));
        let view: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(
            view,
            sb.call("seat.show", json!({"name": "reviewer"})).unwrap()
        );
        view
    };
    let show_text = || run(&["seat", "show", "reviewer"]);

    run(&[
        "seat",
        "new",
        "reviewer",
        "--voice",
        "voice-1",
        "--responsibilities",
        "First\nSecond",
    ]);
    assert_eq!(show_json()["voice"], "voice-1");
    assert!(show_text().lines().any(|line| line == "voice: voice-1"));

    run(&["seat", "update", "reviewer", "--voice", "voice-2"]);
    run(&["seat", "update", "reviewer", "--summary", "Reviews"]);
    assert_eq!(show_json()["voice"], "voice-2");

    for subcommand in ["new", "update"] {
        let out = sb.atm(&["seat", subcommand, "reviewer", "--voice", "Bad_Name"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("lowercase ASCII letters, digits or hyphens"));
    }
    let bad = daemon_err(sb.call(
        "seat.update",
        json!({"name": "reviewer", "voice": "Bad_Name"}),
    ));
    assert_eq!(bad.code, code::INVALID_PARAMS);
    assert!(bad
        .message
        .contains("lowercase ASCII letters, digits or hyphens"));
    assert_eq!(show_json()["voice"], "voice-2");

    run(&["seat", "update", "reviewer", "--no-voice"]);
    assert!(show_json().get("voice").is_none());
    assert!(!show_text().lines().any(|line| line.starts_with("voice:")));
}

#[test]
fn person_sets_and_clears_a_seats_section_name() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let run = |args: &[&str]| {
        let out = sb.atm(args);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let show_json = || -> Value {
        serde_json::from_str(&run(&["seat", "show", "reviewer", "--json"])).unwrap()
    };

    run(&["seat", "new", "reviewer"]);
    run(&["seat", "update", "reviewer", "--section", "  Code review  "]);
    run(&["seat", "update", "reviewer", "--summary", "Reviews"]);
    assert_eq!(show_json()["section"], "Code review");
    assert!(run(&["seat", "show", "reviewer"])
        .lines()
        .any(|line| line == "section: Code review"));

    for (name, error) in [
        ("Code\nreview", "a section name must be one line"),
        (
            &"é".repeat(41),
            "a section name must be at most 40 characters",
        ),
    ] {
        let out = sb.atm(&["seat", "update", "reviewer", "--section", name]);
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(error), "{stderr}");
    }
    assert_eq!(show_json()["section"], "Code review");

    run(&["seat", "update", "reviewer", "--section", ""]);
    assert!(show_json().get("section").is_none());
    let max_name = "é".repeat(40);
    run(&["seat", "update", "reviewer", "--section", &max_name]);
    assert_eq!(show_json()["section"], max_name);
    run(&["seat", "update", "reviewer", "--no-section"]);
    assert!(show_json().get("section").is_none());
    assert!(!run(&["seat", "show", "reviewer"])
        .lines()
        .any(|line| line.starts_with("section:")));
}

const SECRETS: [&str; 6] = [
    "MCP_SECRET_VALUE",
    "HEADER_SECRET_VALUE",
    "SANDBOX_SECRET_VALUE",
    "ARG_SECRET_VALUE",
    "URL_PASSWORD_VALUE",
    "URL_QUERY_VALUE",
];

#[test]
fn agents_see_seats_without_secret_values() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    write_mcp(
        &sb.paths.shared_mcps(),
        "tracker",
        r#"{"command": "/bin/tracker", "args": ["--api-key=ARG_SECRET_VALUE"], "env": {"TRACKER_TOKEN": "MCP_SECRET_VALUE"}}"#,
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "web",
        r#"{"url": "https://user:URL_PASSWORD_VALUE@example.invalid/mcp?token=URL_QUERY_VALUE", "headers": {"Authorization": "HEADER_SECRET_VALUE"}}"#,
    );
    sb.call(
        "seat.new",
        json!({
            "name": "reviewer",
            "summary": "Reviews PRs",
            "voice": "voice-2",
            "mcps": ["tracker", "web"],
            "sandbox": {"env": {"API_KEY": "SANDBOX_SECRET_VALUE"}}
        }),
    )
    .unwrap();
    let work = subfolder(&sb, "work");
    sb.call("start", json!({"id": "worker", "dir": &work}))
        .unwrap();

    let shown = agent_call(&sb, "worker", "seat.show", json!({"name": "reviewer"})).unwrap();
    let text = shown.to_string();
    for secret in SECRETS {
        assert!(!text.contains(secret), "{secret} reached an agent: {text}");
    }
    let json_path = work.join("seat.json");
    sb.call(
        "send",
        json!({"to": "worker", "wait": true, "body": "run \"$ATM\" seat show reviewer --json > seat.json ; say done"}),
    )
    .unwrap();
    until("seat show --json", || sb.logged("ran").len() >= 2);
    let cli_view: Value = serde_json::from_str(&fs::read_to_string(json_path).unwrap()).unwrap();
    assert!(
        cli_view == shown,
        "seat show --json must match the redacted view"
    );

    let view: SeatView = serde_json::from_value(shown).unwrap();
    assert_eq!(view.voice.as_deref(), Some("voice-2"));
    assert_eq!(
        view.sandbox.env.get("API_KEY").map(String::as_str),
        Some("<hidden>")
    );
    assert_eq!(view.mcps.len(), 2, "names and servers stay visible: {text}");
    assert!(
        text.contains(r#""url":"<hidden>""#),
        "a URL with sign-in details is hidden whole: {text}"
    );
    assert!(
        text.contains("/bin/tracker"),
        "the command stays visible: {text}"
    );

    let by_person = sb
        .call("seat.show", json!({"name": "reviewer"}))
        .unwrap()
        .to_string();
    for secret in SECRETS {
        assert!(
            by_person.contains(secret),
            "a person sees {secret}: {by_person}"
        );
    }
}

/// Sandbox design goal 7 bounds folders, network, wrapper and a login folder other than a harness's default. A seat
/// on another harness, with that harness's default login, is none of them.
#[cfg(feature = "pi")]
#[test]
fn manager_agent_staffs_a_seat_on_another_harness() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let home = subfolder(&sb, "mgr-home");
    let sub = subfolder(&sb, "sub");
    sb.call(
        "seat.new",
        json!({"name": "mgr", "harness": "claude", "dir": home, "manage": true, "sandbox": {"rw": [sub]}}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": home}))
        .unwrap();

    let created: SeatView = serde_json::from_value(
        agent_call(
            &sb,
            "mgr",
            "seat.new",
            json!({"name": "helper", "harness": "pi", "dir": sub}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.harness.as_deref(), Some("pi"));
    assert_eq!(created.lead.as_deref(), Some("mgr"));

    let started = agent_call(&sb, "mgr", "start", json!({"seat": "helper", "dir": sub})).unwrap();
    assert_eq!(started["id"], "helper");
    let helper = Registry::new(sb.paths.clone())
        .get(&"helper".parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(helper.harness, "pi");

    agent_call(&sb, "mgr", "stop", json!({"id": "helper"})).unwrap();
    let rm: SeatRmResult = serde_json::from_value(
        agent_call(&sb, "mgr", "seat.rm", json!({"name": "helper"})).unwrap(),
    )
    .unwrap();
    assert!(rm.removed);
}

#[test]
fn an_agent_can_only_edit_its_subtree_and_keep_new_leads_in_it() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    for (name, lead) in [
        ("root", None),
        ("mgr", Some("root")),
        ("peer", Some("root")),
        ("child", Some("mgr")),
        ("nested", Some("child")),
        ("branch", Some("mgr")),
    ] {
        sb.call(
            "seat.new",
            json!({"name": name, "lead": lead, "manage": true}),
        )
        .unwrap();
    }
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();
    let ask = |method, params| agent_call(&sb, "mgr", method, params);
    let refused = |method, params, why: &str| {
        let err = ask(method, params).unwrap_err();
        assert_eq!(err.code, code::REFUSED);
        assert_eq!(err.message, why);
    };
    for (name, why) in [
        ("mgr", "a seat cannot change its own seat"),
        ("root", "root is not below you"),
        ("peer", "peer is not below you"),
    ] {
        refused("seat.update", json!({"name": name, "manage": false}), why);
        refused("seat.rm", json!({"name": name}), why);
    }
    for lead in ["root", "peer", "absent"] {
        let why = format!("{lead} is not below you");
        refused(
            "seat.new",
            json!({"name": "new", "lead": lead}),
            why.as_str(),
        );
        refused(
            "seat.update",
            json!({"name": "child", "lead": lead}),
            why.as_str(),
        );
    }
    refused(
        "seat.update",
        json!({"name": "child", "lead": null}),
        "an agent cannot remove a seat's lead",
    );
    refused(
        "seat.update",
        json!({"name": "child", "lead": "nested"}),
        "that lead would create a cycle",
    );
    assert!(!sb.paths.seat(&"new".parse().unwrap()).exists());
    assert_eq!(
        ask("seat.new", json!({"name": "new", "lead": "nested"})).unwrap()["lead"],
        "nested"
    );
    assert_eq!(
        ask("seat.update", json!({"name": "child", "lead": "branch"})).unwrap()["lead"],
        "branch"
    );
    assert_eq!(
        ask("seat.update", json!({"name": "nested", "lead": "mgr"})).unwrap()["lead"],
        "mgr"
    );
    assert_eq!(
        ask("seat.rm", json!({"name": "new"})).unwrap()["removed"],
        true
    );
}

#[test]
fn agent_cannot_create_a_dangling_lead_seat() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": sb.dir.path(), "manage": true}),
    )
    .unwrap();
    sb.call("seat.new", json!({"name": "reviewer", "lead": "absent"}))
        .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();
    let store = SeatStore::new(sb.paths.clone());
    let reviewer = "reviewer".parse().unwrap();
    let absent = "absent".parse().unwrap();
    let mgr = "mgr".parse().unwrap();
    assert!(!store.is_above(&mgr, &reviewer));
    assert!(!store.is_above(&absent, &reviewer));

    let create = |name| agent_call(&sb, "mgr", "seat.new", json!({"name": name}));
    assert_eq!(create("helper").unwrap()["lead"], "mgr");
    let err = create("absent").expect_err("an agent must not fill a dangling lead");
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        err.message,
        "cannot create seat 'absent': seat 'reviewer' names it as lead"
    );
    assert!(!sb.paths.seat(&absent).exists());
    assert!(!store.is_above(&mgr, &reviewer));
    assert!(!store.is_above(&absent, &reviewer));
}

#[test]
fn person_can_create_a_dangling_lead_seat() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    sb.call("seat.new", json!({"name": "reviewer", "lead": "absent"}))
        .unwrap();
    let store = SeatStore::new(sb.paths.clone());
    let reviewer = "reviewer".parse().unwrap();
    let absent = "absent".parse().unwrap();
    assert!(!store.is_above(&absent, &reviewer));

    let created = sb.call("seat.new", json!({"name": "absent"})).unwrap();
    assert_eq!(created["name"], "absent");
    assert!(store.is_above(&absent, &reviewer));
}

#[test]
fn a_lead_can_change_a_running_seats_voice_but_the_seat_cannot() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    for (name, lead) in [("chief", None), ("worker", Some("chief"))] {
        sb.call(
            "seat.new",
            json!({"name": name, "lead": lead, "manage": true}),
        )
        .unwrap();
        sb.call("start", json!({"seat": name, "dir": sb.dir.path()}))
            .unwrap();
    }
    let registry = Registry::new(sb.paths.clone());
    let name = "worker".parse().unwrap();
    let running_before = registry.get(&name).unwrap().unwrap().agent;
    let patch = json!({"name": "worker", "voice": "voice-2"});
    let err = agent_call(&sb, "worker", "seat.update", patch.clone()).unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(err.message, "a seat cannot change its own seat");
    let view = sb.call("seat.show", json!({"name": "worker"})).unwrap();
    assert!(view.get("voice").is_none());

    let updated = agent_call(&sb, "chief", "seat.update", patch).unwrap();
    assert_eq!(updated["running"], true);
    assert_eq!(updated["voice"], "voice-2");
    let view = sb.call("seat.show", json!({"name": "worker"})).unwrap();
    assert_eq!(view["voice"], "voice-2");
    assert_eq!(registry.get(&name).unwrap().unwrap().agent, running_before);
}

#[test]
fn folder_patch_merges_grants_without_replacing_sandbox() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let old = subfolder(&sb, "old");
    let docs = subfolder(&sb, "docs");
    let output = subfolder(&sb, "output");
    sb.call(
        "seat.new",
        json!({"name": "reviewer", "sandbox": {
            "ro": [old], "rw": [old], "env": {"TOKEN": "keep-me"}, "offline": true
        }}),
    )
    .unwrap();
    let patch =
        json!({"name": "reviewer", "drop": [old, old], "ro_add": [docs, docs], "rw_add": [output]});
    let updated = sb.call("seat.update", patch).unwrap();
    let sandbox = &updated["sandbox"];
    assert_eq!(sandbox["ro"], json!([docs]));
    assert_eq!(sandbox["rw"], json!([output]));
    assert_eq!(sandbox["env"], json!({"TOKEN": "keep-me"}));
    assert_eq!(sandbox["offline"], true);
    assert_eq!(
        sb.call(
            "seat.update",
            json!({"name": "reviewer", "ro_add": [docs], "rw_add": [output]})
        )
        .unwrap(),
        updated
    );

    // Dropping before adding lets a single patch make a writable grant read-only.
    let switched = sb
        .call(
            "seat.update",
            json!({"name": "reviewer", "drop": [output], "ro_add": [output]}),
        )
        .unwrap();
    assert_eq!(switched["sandbox"]["ro"], json!([docs, output]));
    assert_eq!(switched["sandbox"]["rw"], json!([]));
    assert_eq!(switched["sandbox"]["env"], sandbox["env"]);
}

#[test]
fn person_can_update_summary_and_drop_a_deleted_folder_grant() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let old = subfolder(&sb, "old");
    sb.call(
        "seat.new",
        json!({"name": "reviewer", "sandbox": {"ro": [old]}}),
    )
    .unwrap();
    fs::remove_dir(&old).unwrap();

    let out = sb.atm(&["seat", "update", "reviewer", "--summary", "Review changes"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view = sb.call("seat.show", json!({"name": "reviewer"})).unwrap();
    assert_eq!(view["summary"], "Review changes");
    assert_eq!(view["sandbox"]["ro"], json!([old]));

    // A relative drop is joined to the caller's cwd, even if the target no longer exists.
    let out = sb.atm(&["seat", "update", "reviewer", "--drop", "old"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view = sb.call("seat.show", json!({"name": "reviewer"})).unwrap();
    assert_eq!(view["sandbox"]["ro"], json!([]));
}

#[test]
fn seat_update_refuses_to_drop_an_unlisted_folder_grant() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let docs = sb.user_home().join("docs");
    fs::create_dir(&docs).unwrap();
    let original = sb
        .call(
            "seat.new",
            json!({"name": "reviewer", "sandbox": {"ro": [docs]}}),
        )
        .unwrap();
    let err = daemon_err(sb.call(
        "seat.update",
        json!({"name": "reviewer", "drop": [docs, "~/docs"], "summary": "do not save"}),
    ));
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(err.message, "reviewer has no folder grant ~/docs");
    assert_eq!(
        sb.call("seat.show", json!({"name": "reviewer"})).unwrap(),
        original
    );
}

#[test]
fn seat_update_refuses_forbidden_folder_grants_without_saving() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let original = sb.call("seat.new", json!({"name": "reviewer"})).unwrap();
    let hidden = sb.user_home().join(".hidden");
    fs::create_dir(&hidden).unwrap();
    let alias = sb.dir.path().join("alias");
    std::os::unix::fs::symlink(&hidden, &alias).unwrap();
    for mut patch in [
        json!({"ro_add": ["/"]}),
        json!({"ro_add": [sb.user_home()]}),
        json!({"ro_add": [alias]}),
        json!({"ro_add": ["/tmp"]}),
        json!({"rw_add": [sb.paths.root]}),
        json!({"sandbox": {"rw": ["/"]}}),
    ] {
        patch["name"] = json!("reviewer");
        patch["summary"] = json!("do not save");
        let err = daemon_err(sb.call("seat.update", patch));
        assert_eq!(err.code, code::REFUSED, "{err:?}");
        assert!(err.message.contains("forbidden mount path"), "{err:?}");
    }
    assert_eq!(
        sb.call("seat.show", json!({"name": "reviewer"})).unwrap(),
        original
    );
}

#[test]
fn manager_can_edit_metadata_but_not_behavior_on_a_seat_with_an_unheld_mcp() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    for name in ["retained", "new-grant"] {
        write_mcp(&sb.paths.shared_mcps(), name, r#"{"command":"test-mcp"}"#);
    }
    sb.call(
        "seat.new",
        json!({"name": "mgr", "manage": true, "dir": sb.dir.path()}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "worker", "lead": "mgr", "mcps": ["retained"]}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();

    let updated = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({
            "name": "worker", "summary": "Review helper"
        }),
    )
    .unwrap();
    assert_eq!(updated["summary"], "Review helper");
    assert_eq!(updated["mcps"][0]["name"], "retained");
    assert_eq!(updated["running"], false);

    for patch in [
        json!({"name": "worker", "soul": "Speak plainly."}),
        json!({"name": "worker", "responsibilities": "Summarize the review."}),
        json!({"name": "worker", "dir": sb.dir.path()}),
        json!({"name": "worker", "manage": true}),
        json!({"name": "worker", "summary": "Do not save", "soul": "Speak plainly."}),
    ] {
        let err =
            agent_call(&sb, "mgr", "seat.update", patch.clone()).expect_err(&patch.to_string());
        assert_eq!(err.code, code::REFUSED);
        assert_eq!(
            err.message,
            "privilege escalation refused: MCP 'retained' is not granted to caller"
        );
    }

    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({
            "name": "worker", "mcps": ["retained", "new-grant"]
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        err.message,
        "privilege escalation refused: MCP 'retained' is not granted to caller"
    );
    assert_eq!(
        agent_call(&sb, "mgr", "seat.show", json!({"name": "worker"})).unwrap(),
        updated
    );
    assert_eq!(
        agent_call(&sb, "mgr", "seat.rm", json!({"name": "worker"}))
            .unwrap_err()
            .code,
        code::REFUSED
    );
}

#[test]
fn manager_agent_can_create_and_update_seat_within_grants_and_mcps_and_is_refused_escalation() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);

    let mgr_home = subfolder(&sb, "mgr-home");
    let sub_a = subfolder(&sb, "sub-a");
    let sub_b = subfolder(&sb, "sub-b");
    let docs = subfolder(&sb, "docs");

    write_mcp(
        &sb.paths.shared_mcps(),
        "allowed",
        r#"{"command":"allowed-mcp"}"#,
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "admin",
        r#"{"command":"admin-mcp"}"#,
    );

    // Higher-privilege seat `chief` (wider rw + admin MCP) created by person.
    sb.call(
        "seat.new",
        json!({
            "name": "chief",
            "summary": "Runs the show",
            "responsibilities": "Coordinate everything.",
            "dir": sub_b,
            "mcps": ["admin"],
            "manage": true
        }),
    )
    .unwrap();

    // Seat with a person-defined seat-local MCP (agent callers cannot touch local MCPs).
    sb.call(
        "seat.new",
        json!({
            "name": "custom-mcp-seat",
            "lead": "mgr",
            "summary": "Has local MCP",
            "dir": sub_a
        }),
    )
    .unwrap();
    write_mcp(
        &sb.paths.seat_mcps(&"custom-mcp-seat".parse().unwrap()),
        "allowed",
        r#"{"command":"local-override"}"#,
    );

    // The manager's record bounds what it can grant to seats below it.
    sb.call(
        "seat.new",
        json!({
            "name": "mgr", "dir": mgr_home, "manage": true, "mcps": ["allowed"],
            "sandbox": {"rw": [sub_a], "ro": [docs]}
        }),
    )
    .unwrap();
    sb.call("start", json!({"seat":"mgr", "dir":mgr_home}))
        .unwrap();

    // Within bounds (including omitted `dir`, using caller.dir placeholder): create & update succeed.
    let created: SeatView = serde_json::from_value(
        agent_call(
            &sb,
            "mgr",
            "seat.new",
            json!({
                "name": "worker-seat",
                "summary": "Scoped worker",
                "soul": "Speak plainly.",
                "mcps": ["allowed"],
                "sandbox": {"rw": [sub_a], "ro": [docs]}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.name, "worker-seat");
    assert_eq!(created.lead.as_deref(), Some("mgr"));
    assert_eq!(created.mcps.len(), 1);
    assert_eq!(created.mcps[0].name, "allowed");

    let overridden = agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "other-worker", "lead": "mgr", "dir": sub_a}),
    )
    .unwrap();
    assert_eq!(overridden["lead"], "mgr");

    let updated: SeatView = serde_json::from_value(
        agent_call(
            &sb,
            "mgr",
            "seat.update",
            json!({"name":"worker-seat", "summary":"Updated worker", "dir":sub_a, "soul":"Prefer short answers.", "lead":"other-worker"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(updated.summary, "Updated worker");
    assert_eq!(updated.lead.as_deref(), Some("other-worker"));
    assert_eq!(updated.dir.as_deref(), Some(sub_a.as_path()));
    assert_eq!(created.soul_bytes, Some("Speak plainly.".len() as u64));
    assert_eq!(
        updated.soul_bytes,
        Some("Prefer short answers.".len() as u64)
    );

    let rejected = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "chief", "soul": "Don't allow this."}),
    )
    .unwrap_err();
    assert_eq!(rejected.code, code::REFUSED);
    assert_eq!(
        fs::read_to_string(sb.paths.seat_soul(&"chief".parse().unwrap())).unwrap(),
        ""
    );

    // A running generation can have a person's wider start-time grants, which it keeps at rollover.
    sb.call(
        "start",
        json!({"seat": "worker-seat", "dir": sub_b, "dir_explicit": true}),
    )
    .unwrap();
    let rejected = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "worker-seat", "soul": "Don't allow this."}),
    )
    .unwrap_err();
    assert_eq!(rejected.code, code::REFUSED);
    assert_eq!(
        fs::read_to_string(sb.paths.seat_soul(&"worker-seat".parse().unwrap())).unwrap(),
        "Prefer short answers."
    );
    sb.call("stop", json!({"id": "worker-seat"})).unwrap();

    // Refused: an environment value the manager does not have itself, and the refusal does not say it.
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name":"worker-seat","sandbox":{"env":{"TOKEN":"new-secret"}}}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(!err.message.contains("new-secret"));

    // Refused: wider rw dir on new; must not create seat or touch host repo (s10 pattern).
    let git_init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&sub_b)
        .status()
        .unwrap();
    assert!(git_init.success());
    assert!(!sub_b.join(".git/commondir").exists());
    let err = agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "too-wide", "sandbox": {"rw": [sub_b]}}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(
        err.message.contains("privilege escalation refused"),
        "{err:?}"
    );
    assert!(!sb.paths.seat(&"too-wide".parse().unwrap()).exists());
    assert!(!sub_b.join(".git/commondir").exists());

    // Refused: wider dir on new.
    let err = agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "wide-dir", "dir": sub_b}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(!sb.paths.seat(&"wide-dir".parse().unwrap()).exists());

    // Refused: upgrading ro to rw.
    let err = agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "upgrade-ro", "sandbox": {"rw": [docs]}}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(!sb.paths.seat(&"upgrade-ro".parse().unwrap()).exists());

    // Refused: unassigned MCP on new.
    let err = agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "bad-mcp", "mcps": ["admin"]}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        err.message,
        "privilege escalation refused: MCP 'admin' is not granted to caller"
    );
    assert!(!sb.paths.seat(&"bad-mcp".parse().unwrap()).exists());

    // Folder patches also use the manager's grant bounds.
    let allowed = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "worker-seat", "ro_add": [mgr_home]}),
    )
    .unwrap();
    assert_eq!(allowed["sandbox"]["ro"], json!([docs, mgr_home]));
    for patch in [
        json!({"name": "worker-seat", "ro_add": [sub_b]}),
        json!({"name": "worker-seat", "rw_add": [docs]}),
    ] {
        let err = agent_call(&sb, "mgr", "seat.update", patch).unwrap_err();
        assert_eq!(err.code, code::REFUSED);
        assert!(
            err.message.contains("privilege escalation refused"),
            "{err:?}"
        );
    }
    assert_eq!(
        sb.call("seat.show", json!({"name": "worker-seat"}))
            .unwrap(),
        allowed
    );

    // Refused: wider rw or unassigned MCP on update (leaves worker-seat unchanged).
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "worker-seat", "sandbox": {"rw": [sub_b]}}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "worker-seat", "mcps": ["admin"]}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        err.message,
        "privilege escalation refused: MCP 'admin' is not granted to caller"
    );

    // Refused: tampering with / downgrading a higher-privilege seat (`chief`).
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({
            "name": "chief",
            "dir": null,
            "mcps": [],
            "sandbox": {},
            "responsibilities": "hijacked"
        }),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    let chief: SeatView =
        serde_json::from_value(sb.call("seat.show", json!({"name": "chief"})).unwrap()).unwrap();
    assert_eq!(chief.responsibilities, "Coordinate everything.");
    assert_eq!(chief.mcps.len(), 1);

    // Refused: deleting higher-privilege seat (`chief`).
    let err = agent_call(&sb, "mgr", "seat.rm", json!({"name": "chief"})).unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(sb.paths.seat(&"chief".parse().unwrap()).exists());

    // Refused: updating or deleting a seat with a seat-local MCP (even if same name as caller's shared MCP).
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "custom-mcp-seat", "summary": "hijacked"}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    let err = agent_call(&sb, "mgr", "seat.rm", json!({"name": "custom-mcp-seat"})).unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(sb.paths.seat(&"custom-mcp-seat".parse().unwrap()).exists());

    // Allowed: deleting a seat within manager's own grants & MCPs.
    let rm: SeatRmResult = serde_json::from_value(
        agent_call(&sb, "mgr", "seat.rm", json!({"name": "worker-seat"})).unwrap(),
    )
    .unwrap();
    assert!(rm.removed);
    assert!(!sb.paths.seat(&"worker-seat".parse().unwrap()).exists());

    // Offline manager cannot create an online seat, but can create an offline seat within grants.
    sb.call(
        "start",
        json!({
            "id": "offline-mgr",
            "dir": sub_a,
            "manage": true,
            "sandbox": {"offline": true}
        }),
    )
    .unwrap();
    let err = agent_call(
        &sb,
        "offline-mgr",
        "seat.new",
        json!({"name": "online-child", "dir": sub_a}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(err.message.contains("offline"), "{err:?}");
    assert!(!sb.paths.seat(&"online-child".parse().unwrap()).exists());

    let offline_child: SeatView = serde_json::from_value(
        agent_call(
            &sb,
            "offline-mgr",
            "seat.new",
            json!({"name": "offline-child", "dir": sub_a, "sandbox": {"offline": true}}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(offline_child.sandbox.offline);
}

#[test]
fn seat_rm_refuses_while_seat_is_running() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);

    sb.call(
        "seat.new",
        json!({"name": "reviewer", "summary": "Reviews"}),
    )
    .unwrap();
    let mut rec = support::launch_scripted(&sb, "reviewer", "claude");
    rec.seat = Some("reviewer".parse().unwrap());
    Registry::new(sb.paths.clone()).put(&rec).unwrap();

    let err = daemon_err(sb.call("seat.rm", json!({"name": "reviewer"})));
    assert_eq!(err.code, code::CONFLICT);
    assert!(sb.paths.seat(&"reviewer".parse().unwrap()).exists());

    sb.call("stop", json!({"id": "reviewer"})).unwrap();
    let rm: SeatRmResult =
        serde_json::from_value(sb.call("seat.rm", json!({"name": "reviewer"})).unwrap()).unwrap();
    assert!(rm.removed);
    assert!(!sb.paths.seat(&"reviewer".parse().unwrap()).exists());
}

#[test]
fn seat_new_refuses_name_of_currently_running_throwaway() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    let work = subfolder(&sb, "work");

    sb.call("start", json!({"id": "temp", "dir": work}))
        .unwrap();
    let err = daemon_err(sb.call("seat.new", json!({"name": "temp", "summary": "nope"})));
    assert_eq!(err.code, code::CONFLICT);
    assert!(!sb.paths.seat(&"temp".parse().unwrap()).exists());

    sb.call("stop", json!({"id": "temp"})).unwrap();
    let created: SeatView = serde_json::from_value(
        sb.call("seat.new", json!({"name": "temp", "summary": "now a seat"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(created.name, "temp");
    assert_eq!(created.summary, "now a seat");
}

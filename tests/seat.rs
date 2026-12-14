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
use atm_protocol::{
    code, Answer, ChoiceKind, ChoiceSource, ListResult, MeResult, SeatChoicesResult, SeatRmResult,
    WireError,
};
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

fn assert_sandbox_refusal(err: WireError) {
    assert_eq!(err.code, code::REFUSED, "{err:?}");
    assert_eq!(
        err.message,
        "the seat's sandbox settings are not allowed for this caller"
    );
}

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
fn seat_new_refuses_daemon_name() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    let out = sb.atm(&["seat", "new", "atmd"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("'atmd' is reserved for daemon notices"));
    assert!(!sb.paths.seat(&"atmd".parse().unwrap()).exists());
}

#[test]
fn an_existing_seat_with_daemon_name_can_still_start() {
    let sb = Sandbox::new();
    let name = "atmd".parse().unwrap();
    fs::create_dir_all(sb.paths.seat(&name)).unwrap();
    fs::write(sb.paths.seat_config(&name), "harness = 'claude'\n").unwrap();
    let _daemon = sb.atmd(&[]);

    let out = sb.atm(&["start", "--seat", "atmd"]);
    assert!(out.status.success(), "{out:?}");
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
    for lead in ["nested", "child"] {
        refused(
            "seat.update",
            json!({"name": "child", "lead": lead}),
            "that lead would create a cycle",
        );
    }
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
fn seat_requests_log_forbidden_paths_without_exposing_them_to_the_manager() {
    let sb = Sandbox::scripted();
    let log = sb.paths.root.join("atm.log");
    fs::create_dir_all(&sb.paths.root).unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(fs::File::create(&log).unwrap());
    });
    let work = subfolder(&sb, "work");
    let forbidden = sb.user_home().join(".ssh/private-seat-grant");
    fs::create_dir_all(&forbidden).unwrap();
    let alias = work.join("alias");
    std::os::unix::fs::symlink(&work, &alias).unwrap();
    sb.call(
        "seat.new",
        json!({"name": "mgr", "manage": true, "dir": work}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "edit-child", "lead": "mgr", "dir": work}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "remove-child", "lead": "mgr", "dir": work, "sandbox": {"ro": [alias]}}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": work}))
        .unwrap();

    // A once-valid stored grant can become forbidden after its alias is repointed.
    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&forbidden, &alias).unwrap();

    let patch = json!({"name": "edit-child", "sandbox": {"ro": [alias]}});
    for (method, params) in [
        ("seat.update", patch.clone()),
        (
            "seat.new",
            json!({"name": "new-child", "sandbox": {"ro": [alias]}}),
        ),
        ("seat.rm", json!({"name": "remove-child"})),
    ] {
        assert_sandbox_refusal(agent_call(&sb, "mgr", method, params).unwrap_err());
    }
    let logged = fs::read_to_string(&log).unwrap();
    for name in ["edit-child", "new-child", "remove-child"] {
        assert!(
            logged.lines().any(|line| {
                line.contains(&format!("seat '{name}' refused: forbidden mount path"))
                    && line.contains(forbidden.to_str().unwrap())
            }),
            "no detailed refusal for {name}: {logged}"
        );
    }
    assert!(sb
        .paths
        .seat_config(&"remove-child".parse().unwrap())
        .exists());
    assert!(!sb.paths.seat_config(&"new-child".parse().unwrap()).exists());
    let owner_err = daemon_err(sb.call("seat.update", patch));
    assert_eq!(owner_err.code, code::REFUSED);
    assert!(owner_err.message.contains(forbidden.to_str().unwrap()));

    // A lexical path error keeps its actionable reason, not the path. A drop
    // typo only echoes a query the agent supplied, not anything from the host.
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "edit-child", "ro_add": ["relative"]}),
    )
    .unwrap_err();
    assert_eq!(err.message, "sandbox path must be absolute or ~-prefixed");
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "edit-child", "drop": ["relative"]}),
    )
    .unwrap_err();
    assert_eq!(err.message, "edit-child has no folder grant relative");

    let limit = atm_core::seat::MAX_SOUL_BYTES;
    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "edit-child", "soul": "x".repeat(limit + 1)}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::INVALID_PARAMS);
    assert_eq!(
        err.message,
        format!("soul.md exceeds the {limit}-byte soul limit")
    );
    assert_eq!(
        sb.call("seat.show", json!({"name": "edit-child"})).unwrap()["sandbox"]["ro"],
        json!([])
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
fn manager_can_delegate_only_held_logins_for_its_harness() {
    let sb = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    let roots = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let [a, b, other] = ["a", "b", "other"].map(|name| roots.path().join(name));
    for dir in [&a, &b, &other] {
        fs::create_dir(dir).unwrap();
    }
    let alias = roots.path().join("alias-for-b");
    std::os::unix::fs::symlink(&b, &alias).unwrap();

    sb.call(
        "seat.new",
        json!({"name": "mgr", "manage": true, "sandbox": {"logins": [&a, &b]}}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();
    let ask = |method, params| agent_call(&sb, "mgr", method, params);
    let update = |logins| ask("seat.update", json!({"name": "worker", "logins": logins}));
    let new = |name, sandbox| ask("seat.new", json!({"name": name, "sandbox": sandbox}));
    let saved = || sb.call("seat.show", json!({"name": "worker"})).unwrap();
    let refused = |err: WireError| {
        assert_eq!(err.code, code::REFUSED);
        assert_eq!(
            err.message,
            "agent callers can only choose allowed logins for their own harness"
        );
    };

    let inherited = new("inherited", json!({})).unwrap();
    assert_eq!(inherited["sandbox"]["logins"], json!([&a, &b]));
    new("worker", json!({"logins": [&a]})).unwrap();
    assert_eq!(saved()["sandbox"]["logins"], json!([&a]));
    update(json!([&alias])).unwrap();
    assert_eq!(saved()["sandbox"]["logins"], json!([&b]));
    for unheld in [other.clone(), roots.path().join("missing")] {
        refused(update(json!([&b, &unheld])).unwrap_err());
        refused(new("invalid", json!({"logins": [&unheld]})).unwrap_err());
        assert!(!sb.paths.seat_config(&"invalid".parse().unwrap()).exists());
    }
    assert_eq!(saved()["sandbox"]["logins"], json!([&b]));
    let missing_work = sb.dir.path().join("missing-work");
    let err = ask(
        "seat.update",
        json!({"name": "worker", "dir": &missing_work}),
    )
    .unwrap_err();
    assert_sandbox_refusal(err);

    update(Value::Null).unwrap();
    assert!(saved()["sandbox"]["logins"].is_null());

    #[cfg(feature = "pi")]
    {
        update(json!([&a])).unwrap();
        refused(
            ask(
                "seat.update",
                json!({"name": "worker", "harness": "pi", "logins": [&a]}),
            )
            .unwrap_err(),
        );
        assert_eq!(saved()["sandbox"]["logins"], json!([&a]));
        ask(
            "seat.update",
            json!({"name": "worker", "harness": "pi", "logins": null}),
        )
        .unwrap();
        assert_eq!(saved()["harness"], "pi");
        assert!(saved()["sandbox"]["logins"].is_null());
        ask(
            "seat.update",
            json!({"name": "worker", "harness": "claude"}),
        )
        .unwrap();
    }

    // Emulate a stale grant in a run record. The daemon's config/state folder must still be refused.
    let forbidden = sb.paths.preferred_config().parent().unwrap().to_path_buf();
    let registry = Registry::new(sb.paths.clone());
    let mut record = registry.get(&"mgr".parse().unwrap()).unwrap().unwrap();
    record
        .grants
        .logins
        .as_mut()
        .unwrap()
        .push(forbidden.clone());
    registry.put(&record).unwrap();
    refused(update(json!([&forbidden])).unwrap_err());
    refused(new("invalid", json!({"logins": [&forbidden]})).unwrap_err());
    assert!(saved()["sandbox"]["logins"].is_null());
    assert!(!sb.paths.seat_config(&"invalid".parse().unwrap()).exists());

    // The owner is not bounded by the running manager's login grants.
    sb.call("seat.update", json!({"name": "worker", "logins": [&other]}))
        .unwrap();
    assert_eq!(saved()["sandbox"]["logins"], json!([&other]));
    assert_eq!(update(Value::Null).unwrap_err().code, code::REFUSED);
    fs::remove_dir(&other).unwrap();
    let err = update(Value::Null).unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        err.message,
        "privilege escalation refused: seat login grants could not be verified"
    );
    assert_eq!(saved()["sandbox"]["logins"], json!([&other]));
    let logged = fs::read_to_string(log.path()).unwrap();
    assert_eq!(
        logged.matches(other.to_str().unwrap()).count(),
        1,
        "{logged}"
    );
}

#[test]
fn unboxed_manager_can_create_and_edit_seats_with_unused_login_settings() {
    let sb = Sandbox::scripted();
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(sb.paths.config(), "[sandbox]\nprovider = 'none'\n").unwrap();
    let _daemon = sb.atmd(&[]);
    sb.call("seat.new", json!({"name": "mgr", "manage": true}))
        .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();

    let logins = json!([sb.dir.path().join("unused-login")]);
    agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "worker", "sandbox": {"logins": &logins}}),
    )
    .unwrap();
    agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "worker", "summary": "Updated summary"}),
    )
    .unwrap();
    let saved = sb.call("seat.show", json!({"name": "worker"})).unwrap();
    assert_eq!(saved["summary"], "Updated summary");
    assert_eq!(saved["sandbox"]["logins"], logins);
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
    assert_sandbox_refusal(err);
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
        assert_sandbox_refusal(agent_call(&sb, "mgr", "seat.update", patch).unwrap_err());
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
    assert_eq!(
        err.message,
        "privilege escalation refused: offline agent cannot start a networked agent"
    );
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
fn manager_can_remove_or_repoint_a_seat_with_a_deleted_workdir() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let work = subfolder(&sb, "work");
    let old = subfolder(&sb, "work/old/tree");
    let new = subfolder(&sb, "work/new");
    let outside = subfolder(&sb, "outside/gone");
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": work, "manage": true}),
    )
    .unwrap();
    for (name, dir) in [("remove", &old), ("repoint", &old), ("outside", &outside)] {
        sb.call("seat.new", json!({"name": name, "lead": "mgr", "dir": dir}))
            .unwrap();
    }
    sb.call("start", json!({"seat": "mgr", "dir": work}))
        .unwrap();
    fs::remove_dir_all(work.join("old")).unwrap();
    fs::remove_dir(&outside).unwrap();

    let err = agent_call(
        &sb,
        "mgr",
        "seat.update",
        json!({"name": "repoint", "dir": outside.parent().unwrap()}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(
        sb.call("seat.show", json!({"name": "repoint"})).unwrap()["dir"],
        json!(old)
    );

    assert_eq!(
        agent_call(&sb, "mgr", "seat.rm", json!({"name": "remove"})).unwrap()["removed"],
        true
    );
    assert_eq!(
        agent_call(
            &sb,
            "mgr",
            "seat.update",
            json!({"name": "repoint", "dir": new}),
        )
        .unwrap()["dir"],
        json!(new)
    );
    let err = agent_call(&sb, "mgr", "seat.rm", json!({"name": "outside"})).unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert!(sb.paths.seat(&"outside".parse().unwrap()).exists());
}

#[test]
fn manager_can_remove_a_seat_with_a_deleted_claude_worktree() {
    let sb = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    let project = sb.user_home().join("code/project");
    let old = project.join(".claude/worktrees/worker");
    fs::create_dir_all(&old).unwrap();
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": sb.dir.path(), "manage": true, "sandbox": {"rw": [project]}}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();
    agent_call(
        &sb,
        "mgr",
        "seat.new",
        json!({"name": "worker", "dir": old.join(".")}),
    )
    .unwrap();
    fs::remove_dir(&old).unwrap();

    let result = agent_call(&sb, "mgr", "seat.rm", json!({"name": "worker"}))
        .unwrap_or_else(|err| panic!("{err:?}\n{}", fs::read_to_string(log.path()).unwrap()));
    assert_eq!(result["removed"], true);
}

#[test]
fn manager_can_remove_a_seat_with_a_duplicate_deleted_workdir_grant() {
    let sb = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    let project = sb.user_home().join("code/project");
    let old = project.join(".claude/worktrees/worker");
    let other = project.join("other");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir(&other).unwrap();
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": "~/code/project", "manage": true,
               "sandbox": {"rw": ["~/code/project", sb.dir.path()]}}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": sb.dir.path()}))
        .unwrap();
    let harness = if cfg!(feature = "pi") { "pi" } else { "claude" };
    for (name, rw) in [("worker", vec![&old]), ("extra", vec![&old, &other])] {
        sb.call(
            "seat.new",
            json!({"name": name, "lead": "mgr", "harness": harness, "dir": old,
                   "sandbox": {"rw": rw}}),
        )
        .unwrap();
    }
    fs::remove_dir(&old).unwrap();
    fs::remove_dir(&other).unwrap();

    let result = agent_call(&sb, "mgr", "seat.rm", json!({"name": "worker"}))
        .unwrap_or_else(|err| panic!("{err:?}\n{}", fs::read_to_string(log.path()).unwrap()));
    assert_eq!(result["removed"], true);
    assert_sandbox_refusal(
        agent_call(&sb, "mgr", "seat.rm", json!({"name": "extra"})).unwrap_err(),
    );
    assert_eq!(
        sb.call("seat.rm", json!({"name": "extra"})).unwrap()["removed"],
        true
    );
}

#[test]
fn missing_workdir_repair_checks_the_projected_path_for_forbidden_folders() {
    let sb = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    let work = subfolder(&sb, "work");
    let home = sb.user_home();
    let old = home.join(".ssh/gone");
    sb.call(
        "seat.new",
        json!({"name": "mgr", "dir": work, "manage": true}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "guarded", "dir": old, "lead": "mgr"}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "mgr", "dir": work}))
        .unwrap();
    assert!(!old.parent().unwrap().exists());

    // Make the delegated write check permit the ancestor. The separate mount
    // policy normally rejects home as a grant too; assert the projected dot path
    // itself is rejected rather than relying on that ancestor check.
    let registry = Registry::new(sb.paths.clone());
    let mut record = registry.get(&support::agent_id("mgr")).unwrap().unwrap();
    record.grants.writable.push(fs::canonicalize(home).unwrap());
    registry.put(&record).unwrap();

    let err = agent_call(&sb, "mgr", "seat.rm", json!({"name": "guarded"})).unwrap_err();
    assert_sandbox_refusal(err);
    let logged = fs::read_to_string(log.path()).unwrap();
    assert!(
        logged.contains("dot-directories inside home cannot be mounted"),
        "{logged}"
    );
    assert!(sb.paths.seat(&"guarded".parse().unwrap()).exists());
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

#[test]
fn seat_choices_lists_seat_default_library_and_harness_rows_without_secrets() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    // ATM store skills: default, selected library, unselected library, seat-local, and a symlink trap.
    write_skill(
        &sb.paths.shared_skills(),
        "base-skill",
        "---\ndescription: Shared default skill\n---\n",
    );
    write_skill(
        &sb.paths.shared_skills(),
        "review",
        "---\ndescription: Review pull requests\n---\n",
    );
    write_skill(
        &sb.paths.shared_skills(),
        "release-notes",
        "---\ndescription: Draft release notes\n---\n",
    );
    fs::write(sb.paths.skill_defaults(), "skills = [\"base-skill\"]\n").unwrap();

    // ATM store MCPs: selected stdio (with full path + inline token), unselected HTTP (with secret headers), and seat-local.
    write_mcp(
        &sb.paths.shared_mcps(),
        "tracker",
        r#"{"command":"/home/fixture/bin/tracker --token=INLINE_SECRET","args":["--api-key=ARG_SECRET_VALUE"],"env":{"TOKEN":"MCP_SECRET_VALUE"}}"#,
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "docs",
        r#"{"url":"https://docs.example.invalid/mcp","headers":{"Authorization":"HEADER_SECRET_VALUE"}}"#,
    );

    // Claude harness fixtures in the sandbox's private HOME.
    let claude_dir = sb.user_home().join(".claude");
    write_skill(
        &claude_dir.join("skills"),
        "harness-skill",
        "---\ndescription: Installed in Claude\n---\n",
    );
    let plugin_dir = claude_dir.join("plugins/cache/demo/helper/1.0.0");
    write_skill(
        &plugin_dir.join("skills"),
        "triage",
        "---\ndescription: Plugin triage skill\n---\n",
    );
    fs::create_dir_all(claude_dir.join("plugins")).unwrap();
    fs::write(
        claude_dir.join("plugins/installed_plugins.json"),
        json!({
            "version": 2,
            "plugins": {
                "helper@demo": [{"scope": "user", "installPath": plugin_dir}]
            }
        })
        .to_string(),
    )
    .unwrap();
    // Host ~/.claude.json must NOT be read (boxed Claude reads <config_dir>/.claude.json).
    fs::write(
        sb.user_home().join(".claude.json"),
        r#"{"mcpServers":{"host-personal":{"command":"HOST_PERSONAL_SECRET"}}}"#,
    )
    .unwrap();
    fs::write(
        claude_dir.join(".claude.json"),
        json!({
            "oauthAccount": {"email": "OAUTH_SECRET_EMAIL"},
            "mcpServers": {
                "claude-http": {
                    "url": "https://api.example.invalid/mcp?token=CLAUDE_URL_SECRET",
                    "headers": {"Authorization": "CLAUDE_HEADER_SECRET"}
                },
                "claude-stdio": {
                    "command": "/usr/bin/demo-mcp --token=CLAUDE_INLINE_SECRET",
                    "args": ["--secret=CLAUDE_ARG_SECRET"],
                    "env": {"KEY": "CLAUDE_ENV_SECRET"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        claude_dir.join(".credentials.json"),
        r#"{"accessToken":"CLAUDE_CRED_SECRET"}"#,
    )
    .unwrap();

    sb.call(
        "seat.new",
        json!({
            "name": "reviewer",
            "harness": "claude",
            "model": "claude-opus-5-5",
            "effort": "high",
            "skills": ["review"],
            "mcps": ["tracker"]
        }),
    )
    .unwrap();
    let seat_name = "reviewer".parse().unwrap();
    write_skill(
        &sb.paths.seat_skills(&seat_name),
        "local-tip",
        "---\ndescription: Seat-only workflow\n---\n",
    );
    // Symlink in seat-writable skills/ must be ignored, never followed.
    let outside_secret = sb.dir.path().join("outside-skill");
    write_skill(
        &outside_secret,
        "trap",
        "---\ndescription: SYMLINK_SECRET\n---\n",
    );
    std::os::unix::fs::symlink(
        outside_secret.join("trap"),
        sb.paths.seat_skills(&seat_name).join("trap"),
    )
    .unwrap();
    write_mcp(
        &sb.paths.seat_mcps(&seat_name),
        "local-mcp",
        r#"{"command":"/bin/local-mcp","env":{"K":"LOCAL_ENV_SECRET"}}"#,
    );

    let raw = sb
        .call("seat.choices", json!({"name": "reviewer"}))
        .unwrap();
    let wire = raw.to_string();
    for secret in [
        "HOST_PERSONAL_SECRET",
        "host-personal",
        "INLINE_SECRET",
        "CLAUDE_INLINE_SECRET",
        "home/fixture",
        "ARG_SECRET_VALUE",
        "MCP_SECRET_VALUE",
        "HEADER_SECRET_VALUE",
        "LOCAL_ENV_SECRET",
        "OAUTH_SECRET_EMAIL",
        "CLAUDE_URL_SECRET",
        "CLAUDE_HEADER_SECRET",
        "CLAUDE_ARG_SECRET",
        "CLAUDE_ENV_SECRET",
        "CLAUDE_CRED_SECRET",
        "SYMLINK_SECRET",
    ] {
        assert!(!wire.contains(secret), "{secret} leaked in {wire}");
    }

    let choices: SeatChoicesResult = serde_json::from_value(raw).unwrap();
    assert_eq!(choices.harness.as_deref(), Some("claude"));
    assert!(
        choices.live.is_empty(),
        "stopped Claude seat has no live kinds"
    );
    let find = |kind, name, source| {
        choices
            .rows
            .iter()
            .find(|r| r.kind == kind && r.name == name && r.source == source)
            .cloned()
    };

    let local_skill = find(ChoiceKind::Skill, "local-tip", ChoiceSource::Seat).unwrap();
    assert_eq!(local_skill.description, "Seat-only workflow");
    assert!(!local_skill.current);

    let default_skill = find(ChoiceKind::Skill, "base-skill", ChoiceSource::Default).unwrap();
    assert_eq!(default_skill.description, "Shared default skill");
    assert!(!default_skill.current);

    let selected_skill = find(ChoiceKind::Skill, "review", ChoiceSource::Library).unwrap();
    assert_eq!(selected_skill.description, "Review pull requests");
    assert!(selected_skill.current);

    let unselected_skill = find(ChoiceKind::Skill, "release-notes", ChoiceSource::Library).unwrap();
    assert!(!unselected_skill.current);

    let harness_skill = find(ChoiceKind::Skill, "harness-skill", ChoiceSource::Harness).unwrap();
    assert_eq!(harness_skill.description, "Installed in Claude");
    assert!(!harness_skill.current);

    let plugin_skill = find(ChoiceKind::Skill, "helper:triage", ChoiceSource::Harness).unwrap();
    assert_eq!(plugin_skill.description, "Plugin triage skill");
    assert!(!plugin_skill.current);

    let local_mcp = find(ChoiceKind::Mcp, "local-mcp", ChoiceSource::Seat).unwrap();
    assert_eq!(local_mcp.description, "local-mcp");
    assert!(!local_mcp.current);

    let selected_mcp = find(ChoiceKind::Mcp, "tracker", ChoiceSource::Library).unwrap();
    assert_eq!(selected_mcp.description, "tracker");
    assert!(selected_mcp.current);

    let unselected_mcp = find(ChoiceKind::Mcp, "docs", ChoiceSource::Library).unwrap();
    assert_eq!(
        unselected_mcp.description,
        "https://docs.example.invalid/mcp"
    );
    assert!(!unselected_mcp.current);

    let claude_http = find(ChoiceKind::Mcp, "claude-http", ChoiceSource::Harness).unwrap();
    assert_eq!(
        claude_http.description,
        "https://api.example.invalid/<hidden>"
    );
    assert!(!claude_http.current);

    let claude_stdio = find(ChoiceKind::Mcp, "claude-stdio", ChoiceSource::Harness).unwrap();
    assert_eq!(claude_stdio.description, "demo-mcp");
    assert!(!claude_stdio.current);

    // Fixed Claude aliases plus the seat's custom full model ID.
    let models: Vec<_> = choices
        .rows
        .iter()
        .filter(|r| r.kind == ChoiceKind::Model)
        .map(|r| (r.name.as_str(), r.source, r.current))
        .collect();
    assert_eq!(
        models,
        [
            ("fable", ChoiceSource::Harness, false),
            ("opus", ChoiceSource::Harness, false),
            ("sonnet", ChoiceSource::Harness, false),
            ("haiku", ChoiceSource::Harness, false),
            ("claude-opus-5-5", ChoiceSource::Seat, true),
        ]
    );

    let efforts: Vec<_> = choices
        .rows
        .iter()
        .filter(|r| r.kind == ChoiceKind::Effort)
        .map(|r| (r.name.as_str(), r.source, r.current))
        .collect();
    assert_eq!(
        efforts,
        [
            ("low", ChoiceSource::Harness, false),
            ("medium", ChoiceSource::Harness, false),
            ("high", ChoiceSource::Harness, true),
            ("xhigh", ChoiceSource::Harness, false),
            ("max", ChoiceSource::Harness, false),
        ]
    );

    // Custom login dir uses its own .claude.json and skills instead of ~/.claude.
    let alt_root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let alt_login = alt_root.path().join("claude-alt");
    write_skill(
        &alt_login.join("skills"),
        "alt-skill",
        "---\ndescription: Alt login skill\n---\n",
    );
    fs::write(
        alt_login.join(".claude.json"),
        r#"{"mcpServers":{"alt-mcp":{"command":"alt-cmd"}}}"#,
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "alt-seat",
            "harness": "claude",
            "model": "opus",
            "sandbox": {"logins": [alt_login]}
        }),
    )
    .unwrap();
    let alt: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "alt-seat"}))
            .unwrap(),
    )
    .unwrap();
    assert!(alt.rows.iter().any(|r| r.kind == ChoiceKind::Skill
        && r.name == "alt-skill"
        && r.source == ChoiceSource::Harness));
    assert!(!alt.rows.iter().any(|r| r.name == "harness-skill"));
    assert!(alt
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Mcp && r.name == "alt-mcp" && r.description == "alt-cmd"));
    assert!(!alt.rows.iter().any(|r| r.name == "claude-stdio"));
    assert!(alt.rows.iter().any(|r| r.kind == ChoiceKind::Model
        && r.name == "opus"
        && r.source == ChoiceSource::Harness
        && r.current));
    assert!(
        !alt.rows
            .iter()
            .any(|r| r.kind == ChoiceKind::Model && r.source == ChoiceSource::Seat),
        "matched alias should not add a duplicate seat model row"
    );

    // Non-existent seat returns NOT_FOUND.
    let err = daemon_err(sb.call("seat.choices", json!({"name": "missing"})));
    assert_eq!(err.code, code::NOT_FOUND);

    #[cfg(feature = "pi")]
    {
        sb.call(
            "seat.new",
            json!({"name": "pi-seat", "harness": "pi", "model": "openai-codex/gpt-demo", "effort": "xhigh"}),
        )
        .unwrap();
        let pi: SeatChoicesResult =
            serde_json::from_value(sb.call("seat.choices", json!({"name": "pi-seat"})).unwrap())
                .unwrap();
        assert_eq!(pi.harness.as_deref(), Some("pi"));
        assert!(!pi
            .rows
            .iter()
            .any(|r| matches!(r.kind, ChoiceKind::Skill | ChoiceKind::Mcp)
                && r.source == ChoiceSource::Harness));
        assert!(pi.rows.iter().any(|r| {
            r.kind == ChoiceKind::Model
                && r.name == "openai-codex/gpt-demo"
                && r.source == ChoiceSource::Seat
                && r.current
        }));
        assert!(pi.rows.iter().any(|r| {
            r.kind == ChoiceKind::Effort
                && r.name == "xhigh"
                && r.source == ChoiceSource::Harness
                && r.current
        }));
    }

    #[cfg(feature = "codex")]
    {
        sb.call(
            "seat.new",
            json!({"name": "codex-seat", "harness": "codex", "model": "gpt-demo"}),
        )
        .unwrap();
        let codex: SeatChoicesResult = serde_json::from_value(
            sb.call("seat.choices", json!({"name": "codex-seat"}))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(codex.harness.as_deref(), Some("codex"));
        assert!(!codex.rows.iter().any(|r| r.source == ChoiceSource::Harness));
        assert!(codex.rows.iter().any(|r| {
            r.kind == ChoiceKind::Model
                && r.name == "gpt-demo"
                && r.source == ChoiceSource::Seat
                && r.current
        }));
    }
}

#[test]
fn seat_choices_enforces_update_auth_and_scrubs_mcp_urls_for_agents() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let work = subfolder(&sb, "work");

    write_mcp(
        &sb.paths.shared_mcps(),
        "api",
        r#"{"url":"https://api.example.invalid/mcp?token=URL_QUERY_VALUE","headers":{"Authorization":"HEADER_SECRET_VALUE"}}"#,
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "auth-url",
        r#"{"url":"https://user:URL_PASSWORD_VALUE@api.example.invalid/mcp"}"#,
    );

    sb.call(
        "seat.new",
        json!({"name": "chief", "dir": &work, "manage": true, "mcps": ["api"]}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "lead", "lead": "chief", "dir": &work, "manage": true, "mcps": ["api"]}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "worker", "lead": "lead", "dir": &work, "mcps": ["api"]}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "privileged-worker", "lead": "lead", "dir": &work, "mcps": ["auth-url"]}),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({"name": "peer", "dir": &work, "manage": true}),
    )
    .unwrap();

    for seat in ["chief", "lead", "worker"] {
        sb.call("start", json!({"seat": seat, "dir": &work}))
            .unwrap();
    }

    // Owner sees full library MCP URL (never headers), and live [model, effort] for running Claude.
    let owner: SeatChoicesResult =
        serde_json::from_value(sb.call("seat.choices", json!({"name": "worker"})).unwrap())
            .unwrap();
    assert_eq!(owner.harness.as_deref(), Some("claude"));
    assert_eq!(owner.live, [ChoiceKind::Model, ChoiceKind::Effort]);
    assert!(owner.rows.iter().any(|r| {
        r.kind == ChoiceKind::Mcp
            && r.name == "api"
            && r.description == "https://api.example.invalid/mcp?token=URL_QUERY_VALUE"
            && r.current
    }));

    // Stopped Claude seat has no live kinds.
    let stopped_peer: SeatChoicesResult =
        serde_json::from_value(sb.call("seat.choices", json!({"name": "peer"})).unwrap()).unwrap();
    assert!(stopped_peer.live.is_empty());

    // Direct managing lead and managing ancestor can ask, and receive scrubbed URL origins.
    for caller in ["lead", "chief"] {
        let raw = agent_call(&sb, caller, "seat.choices", json!({"name": "worker"})).unwrap();
        let text = raw.to_string();
        for secret in [
            "URL_QUERY_VALUE",
            "URL_PASSWORD_VALUE",
            "HEADER_SECRET_VALUE",
        ] {
            assert!(
                !text.contains(secret),
                "{secret} leaked to {caller}: {text}"
            );
        }
        let choices: SeatChoicesResult = serde_json::from_value(raw).unwrap();
        assert_eq!(choices.live, [ChoiceKind::Model, ChoiceKind::Effort]);
        assert!(choices.rows.iter().any(|r| {
            r.kind == ChoiceKind::Mcp
                && r.name == "api"
                && r.description == "https://api.example.invalid/<hidden>"
                && r.current
        }));
        assert!(choices.rows.iter().any(|r| {
            r.kind == ChoiceKind::Mcp && r.name == "auth-url" && r.description == "<hidden>"
        }));
    }

    // Managing seat cannot ask for itself, its lead, an unrelated peer, or a child with wider grants/MCPs.
    for target in ["lead", "chief", "peer", "privileged-worker"] {
        let err = agent_call(&sb, "lead", "seat.choices", json!({"name": target})).unwrap_err();
        assert_eq!(err.code, code::REFUSED, "lead -> {target}: {err:?}");
    }

    // Non-managing seat cannot ask for anyone (including itself).
    for target in ["worker", "lead"] {
        let err = agent_call(&sb, "worker", "seat.choices", json!({"name": target})).unwrap_err();
        assert_eq!(err.code, code::REFUSED, "worker -> {target}: {err:?}");
    }

    // Stopping worker clears its live kinds.
    sb.call("stop", json!({"id": "worker"})).unwrap();
    let after_stop: SeatChoicesResult =
        serde_json::from_value(sb.call("seat.choices", json!({"name": "worker"})).unwrap())
            .unwrap();
    assert!(after_stop.live.is_empty());

    // Running non-Claude seat whose commands() does not allow /model or /effort has empty live.
    #[cfg(feature = "pi")]
    {
        sb.call(
            "seat.new",
            json!({"name": "pi-worker", "harness": "pi", "dir": &work}),
        )
        .unwrap();
        sb.call("start", json!({"seat": "pi-worker", "dir": &work}))
            .unwrap();
        let pi_live: SeatChoicesResult = serde_json::from_value(
            sb.call("seat.choices", json!({"name": "pi-worker"}))
                .unwrap(),
        )
        .unwrap();
        assert!(pi_live.live.is_empty());
    }
}

#[test]
fn seat_choices_security_hides_corrupt_config_and_enforces_login_grants() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let work = subfolder(&sb, "work");

    // Seed shared library skill and default ~/.claude harness entries.
    write_skill(
        &sb.paths.shared_skills(),
        "lib-skill",
        "---\ndescription: Shared library skill\n---\n",
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "corrupt-mcp",
        r#"{"command":"ok-cmd"}"#,
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "assign-slash",
        r#"{"command":"TOKEN=secret_part/leaked_part /usr/bin/mcp"}"#,
    );
    let default_claude = sb.user_home().join(".claude");
    write_skill(
        &default_claude.join("skills"),
        "default-harness-skill",
        "---\ndescription: Owner default login skill\n---\n",
    );
    fs::write(
        default_claude.join(".claude.json"),
        r#"{"mcpServers":{"default-harness-mcp":{"command":"/home/fixture/bin/default-bin"}}}"#,
    )
    .unwrap();

    // Two distinct custom Claude login folders outside /tmp (required by check_login_dir).
    let login_root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let alt_login = login_root.path().join("claude-alt");
    write_skill(
        &alt_login.join("skills"),
        "alt-harness-skill",
        "---\ndescription: Alt login skill\n---\n",
    );
    fs::write(
        alt_login.join(".claude.json"),
        r#"{"mcpServers":{"alt-harness-mcp":{"command":"alt-bin"}}}"#,
    )
    .unwrap();
    let other_login = login_root.path().join("claude-other");
    write_skill(
        &other_login.join("skills"),
        "other-harness-skill",
        "---\ndescription: Other login skill\n---\n",
    );
    fs::write(
        other_login.join(".claude.json"),
        r#"{"mcpServers":{"other-harness-mcp":{"command":"other-bin"}}}"#,
    )
    .unwrap();

    // Restricted manager running on alt_login, plus an outside peer seat.
    sb.call(
        "seat.new",
        json!({
            "name": "alt-mgr",
            "dir": &work,
            "manage": true,
            "mcps": ["corrupt-mcp"],
            "sandbox": {"logins": [&alt_login]}
        }),
    )
    .unwrap();
    sb.call("seat.new", json!({"name": "outside-peer", "dir": &work}))
        .unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "default-child",
            "lead": "alt-mgr",
            "dir": &work,
            "skills": ["lib-skill"],
            "model": "opus",
            "effort": "high"
        }),
    )
    .unwrap();
    write_skill(
        &sb.paths.seat_skills(&"default-child".parse().unwrap()),
        "own-skill",
        "---\ndescription: Child own skill\n---\n",
    );
    sb.call(
        "seat.new",
        json!({
            "name": "same-login-child",
            "lead": "alt-mgr",
            "dir": &work,
            "sandbox": {"logins": [&alt_login]}
        }),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "other-login-child",
            "lead": "alt-mgr",
            "dir": &work,
            "sandbox": {"logins": [&other_login]}
        }),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "bad-mcp-child",
            "lead": "alt-mgr",
            "dir": &work,
            "mcps": ["corrupt-mcp"]
        }),
    )
    .unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "forbidden-ro-child",
            "lead": "alt-mgr",
            "dir": &work
        }),
    )
    .unwrap();
    let wider_ro = subfolder(&sb, "SECRET_RO_FOLDER");
    sb.call(
        "seat.new",
        json!({
            "name": "wider-ro-child",
            "lead": "alt-mgr",
            "dir": &work,
            "sandbox": {"ro": [&wider_ro]}
        }),
    )
    .unwrap();

    sb.call("start", json!({"seat": "alt-mgr", "dir": &work}))
        .unwrap();
    #[cfg(feature = "pi")]
    {
        sb.call(
            "seat.new",
            json!({"name": "pi-mgr", "harness": "pi", "dir": &work, "manage": true}),
        )
        .unwrap();
        sb.call(
            "seat.new",
            json!({"name": "claude-sub", "lead": "pi-mgr", "harness": "claude", "dir": &work, "skills": ["lib-skill"]}),
        )
        .unwrap();
        sb.call("start", json!({"seat": "pi-mgr", "dir": &work}))
            .unwrap();
    }

    // 1) Corrupt an outside seat's seat.toml with a secret sentinel: outside manager must get
    //    REFUSED without any config text or snippet.
    fs::write(
        sb.paths.seat_config(&"outside-peer".parse().unwrap()),
        "summary = \"SECRET_OUTSIDE_CONFIG_LINE\"\nbroken = [\n",
    )
    .unwrap();
    for method in ["seat.choices", "seat.update"] {
        let err = agent_call(&sb, "alt-mgr", method, json!({"name": "outside-peer"})).unwrap_err();
        assert_eq!(err.code, code::REFUSED, "{method}: {err:?}");
        assert_eq!(err.message, "outside-peer is not below you", "{method}");
        assert!(
            !err.message.contains("SECRET_OUTSIDE_CONFIG_LINE"),
            "{method} leaked config text: {err:?}"
        );
    }

    // Corrupt a child seat's MCP file after start: manager gets fixed redacted text, no file content.
    fs::write(
        sb.paths.shared_mcps().join("corrupt-mcp.json"),
        "{SECRET_MCP_SNIPPET",
    )
    .unwrap();
    let err = agent_call(
        &sb,
        "alt-mgr",
        "seat.choices",
        json!({"name": "bad-mcp-child"}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(err.message, "seat config is unreadable");
    assert!(!err.message.contains("SECRET_MCP_SNIPPET"));

    // Child whose sandbox.ro names a forbidden host path (or a folder outside caller's grants):
    // seat.choices returns REFUSED with fixed text and never exposes host paths to agent callers.
    let forbidden_dir = sb.user_home().join(".ssh/FORBIDDEN_PATH_SENTINEL");
    fs::create_dir_all(&forbidden_dir).unwrap();
    let forbidden_cfg_path = sb.paths.seat_config(&"forbidden-ro-child".parse().unwrap());
    fs::write(
        &forbidden_cfg_path,
        format!(
            "lead = \"alt-mgr\"\ndir = \"{}\"\n\n[sandbox]\nro = [\"{}\"]\n",
            work.display(),
            forbidden_dir.display()
        ),
    )
    .unwrap();

    for target in ["forbidden-ro-child", "wider-ro-child"] {
        let err = agent_call(&sb, "alt-mgr", "seat.choices", json!({"name": target})).unwrap_err();
        assert_sandbox_refusal(err);
    }
    // Owner can still inspect forbidden-ro-child.
    let owner_forbidden: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "forbidden-ro-child"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(owner_forbidden.harness.as_deref(), Some("claude"));

    // 2) Installed harness rows (skills, plugin skills, MCPs) are OWNER-ONLY; agent callers
    //    (whether on another login, the same login, or another harness) get store rows plus fixed
    //    model/effort rows, never installed harness skills or MCPs.
    let has_installed_harness = |rows: &[atm_protocol::SeatChoice]| {
        rows.iter().any(|r| {
            r.source == ChoiceSource::Harness
                && matches!(r.kind, ChoiceKind::Skill | ChoiceKind::Mcp)
        })
    };

    let restricted: SeatChoicesResult = serde_json::from_value(
        agent_call(
            &sb,
            "alt-mgr",
            "seat.choices",
            json!({"name": "default-child"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        !has_installed_harness(&restricted.rows),
        "agent caller must get no harness skill/MCP rows: {:?}",
        restricted.rows
    );
    assert!(restricted.rows.iter().any(|r| {
        r.kind == ChoiceKind::Mcp
            && r.name == "assign-slash"
            && r.source == ChoiceSource::Library
            && r.description == "<hidden>"
    }));
    let restricted_wire = serde_json::to_string(&restricted).unwrap();
    assert!(
        !restricted_wire.contains("secret_part") && !restricted_wire.contains("leaked_part"),
        "assignment value with slash leaked: {restricted_wire}"
    );
    assert!(restricted.rows.iter().any(|r| {
        r.kind == ChoiceKind::Skill
            && r.name == "lib-skill"
            && r.source == ChoiceSource::Library
            && r.current
    }));
    assert!(restricted.rows.iter().any(|r| {
        r.kind == ChoiceKind::Skill && r.name == "own-skill" && r.source == ChoiceSource::Seat
    }));
    assert!(restricted.rows.iter().any(|r| {
        r.kind == ChoiceKind::Model
            && r.name == "opus"
            && r.source == ChoiceSource::Harness
            && r.current
    }));
    assert!(restricted.rows.iter().any(|r| {
        r.kind == ChoiceKind::Effort
            && r.name == "high"
            && r.source == ChoiceSource::Harness
            && r.current
    }));

    // Even when the manager shares the child's login (same-login-child), installed harness
    // skills/MCPs are omitted for agents (covered by owner-only rule; avoids seat-planted
    // .claude.json MCPs reaching a manager), while fixed models/efforts remain available.
    let same_login_agent: SeatChoicesResult = serde_json::from_value(
        agent_call(
            &sb,
            "alt-mgr",
            "seat.choices",
            json!({"name": "same-login-child"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        !has_installed_harness(&same_login_agent.rows),
        "same-login agent must still get no harness skill/MCP rows: {:?}",
        same_login_agent.rows
    );
    assert!(same_login_agent
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Model && r.name == "opus"));

    // Owner asking about same-login-child DOES see alt_login harness skills and MCPs.
    let same_login_owner: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "same-login-child"}))
            .unwrap(),
    )
    .unwrap();
    assert!(same_login_owner.rows.iter().any(|r| {
        r.kind == ChoiceKind::Skill
            && r.name == "alt-harness-skill"
            && r.source == ChoiceSource::Harness
    }));
    assert!(same_login_owner.rows.iter().any(|r| {
        r.kind == ChoiceKind::Mcp
            && r.name == "alt-harness-mcp"
            && r.description == "alt-bin"
            && r.source == ChoiceSource::Harness
    }));
    assert!(!same_login_owner
        .rows
        .iter()
        .any(|r| r.name == "default-harness-skill" || r.name == "default-harness-mcp"));

    // Child configured with an ungranted custom login is refused by the shared seat.update bounds check.
    let err = agent_call(
        &sb,
        "alt-mgr",
        "seat.choices",
        json!({"name": "other-login-child"}),
    )
    .unwrap_err();
    assert_eq!(err.code, code::REFUSED);

    // Cross-harness manager (pi) managing a default-login Claude child gets store rows and fixed
    // Claude model/effort rows, with no installed Claude skill/MCP rows.
    #[cfg(feature = "pi")]
    {
        let cross: SeatChoicesResult = serde_json::from_value(
            agent_call(&sb, "pi-mgr", "seat.choices", json!({"name": "claude-sub"})).unwrap(),
        )
        .unwrap();
        assert!(
            !has_installed_harness(&cross.rows),
            "pi manager must get no installed Claude skill/MCP rows: {:?}",
            cross.rows
        );
        assert!(cross
            .rows
            .iter()
            .any(|r| r.kind == ChoiceKind::Skill && r.name == "lib-skill" && r.current));
        assert!(cross
            .rows
            .iter()
            .any(|r| r.kind == ChoiceKind::Model && r.name == "opus"));
    }
}

#[test]
fn seat_choices_uses_active_login_when_running_and_first_configured_when_stopped() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    let work = subfolder(&sb, "work");

    let login_root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let login_a = login_root.path().join("claude-a");
    let login_b = login_root.path().join("claude-b");
    write_skill(
        &login_a.join("skills"),
        "login-a-skill",
        "---\ndescription: From first login\n---\n",
    );
    fs::write(
        login_a.join(".claude.json"),
        r#"{"mcpServers":{"login-a-mcp":{"command":"/bin/a-bin"}}}"#,
    )
    .unwrap();
    write_skill(
        &login_b.join("skills"),
        "login-b-skill",
        "---\ndescription: From second login\n---\n",
    );
    fs::write(
        login_b.join(".claude.json"),
        r#"{"mcpServers":{"login-b-mcp":{"command":"/bin/b-bin"}}}"#,
    )
    .unwrap();

    sb.call(
        "seat.new",
        json!({
            "name": "multi-login",
            "harness": "claude",
            "dir": &work,
            "sandbox": {"logins": [&login_a, &login_b]}
        }),
    )
    .unwrap();

    // Stopped: inspects the first configured login (login_a).
    let stopped: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "multi-login"}))
            .unwrap(),
    )
    .unwrap();
    assert!(stopped
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-a-skill"));
    assert!(stopped
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Mcp && r.name == "login-a-mcp" && r.description == "a-bin"));
    assert!(!stopped
        .rows
        .iter()
        .any(|r| r.name == "login-b-skill" || r.name == "login-b-mcp"));

    // Running on login_b: inspects the running seat's active login (login_b).
    sb.call(
        "start",
        json!({
            "seat": "multi-login",
            "dir": &work,
            "sandbox": {"auth_dir": &login_b},
            "auth_explicit": true
        }),
    )
    .unwrap();
    let running: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "multi-login"}))
            .unwrap(),
    )
    .unwrap();
    assert!(running
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-b-skill"));
    assert!(running
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Mcp && r.name == "login-b-mcp" && r.description == "b-bin"));
    assert!(!running
        .rows
        .iter()
        .any(|r| r.name == "login-a-skill" || r.name == "login-a-mcp"));

    // Stopped again: falls back to the first configured login (login_a).
    sb.call("stop", json!({"id": "multi-login"})).unwrap();
    let stopped_again: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "multi-login"}))
            .unwrap(),
    )
    .unwrap();
    assert!(stopped_again
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-a-skill"));
    assert!(!stopped_again.rows.iter().any(|r| r.name == "login-b-skill"));

    // Owner-configured symlink in a login path still works because check_choices_login_dir canonicalizes it.
    let owner_link = login_root.path().join("owner-link-to-a");
    std::os::unix::fs::symlink(&login_a, &owner_link).unwrap();
    sb.call(
        "seat.new",
        json!({
            "name": "linked-login",
            "harness": "claude",
            "dir": &work,
            "sandbox": {"logins": [&owner_link]}
        }),
    )
    .unwrap();
    let linked: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "linked-login"}))
            .unwrap(),
    )
    .unwrap();
    assert!(linked
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-a-skill"));

    // Swapping a running seat's cached active login for a symlink to a forbidden folder fails closed
    // (re-checked via check_choices_login_dir): zero installed rows, fixed models/efforts only.
    // Launch directly (no bwrap watch_locks) so deleting swap_login does not trigger a concurrent
    // lock-kill while seat.choices is testing the running seat path.
    let swap_login = login_root.path().join("swappable-login");
    write_skill(
        &swap_login.join("skills"),
        "before-swap",
        "---\ndescription: Before swap\n---\n",
    );
    sb.call(
        "seat.new",
        json!({
            "name": "swap-seat",
            "harness": "claude",
            "dir": &work,
            "sandbox": {"logins": [&swap_login]}
        }),
    )
    .unwrap();
    let swap_login_canon = fs::canonicalize(&swap_login).unwrap();
    let mut swap_rec = support::launch_scripted(&sb, "swap-seat", "claude");
    swap_rec.seat = Some("swap-seat".parse().unwrap());
    swap_rec.grants.active_login = Some(swap_login_canon.clone());
    swap_rec.grants.custom_auth_dir = Some(swap_login_canon);
    Registry::new(sb.paths.clone()).put(&swap_rec).unwrap();

    let forbidden_target = sb.user_home().join(".ssh/swapped-target");
    write_skill(
        &forbidden_target.join("skills"),
        "ssh-skill",
        "---\ndescription: SECRET_SSH_SWAP\n---\n",
    );
    fs::write(
        forbidden_target.join(".claude.json"),
        r#"{"mcpServers":{"ssh-mcp":{"command":"/bin/ssh-bin"}}}"#,
    )
    .unwrap();
    fs::remove_dir_all(&swap_login).unwrap();
    std::os::unix::fs::symlink(&forbidden_target, &swap_login).unwrap();

    assert!(Registry::new(sb.paths.clone())
        .get(&support::agent_id("swap-seat"))
        .unwrap()
        .is_some());
    let after_swap: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "swap-seat"}))
            .unwrap(),
    )
    .unwrap();
    assert!(
        !after_swap.rows.iter().any(|r| {
            r.source == ChoiceSource::Harness
                && matches!(r.kind, ChoiceKind::Skill | ChoiceKind::Mcp)
        }),
        "swapped active login to forbidden target must yield no installed rows: {:?}",
        after_swap.rows
    );
    assert!(after_swap
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Model && r.name == "opus"));
    sb.call("stop", json!({"id": "swap-seat"})).unwrap();

    // Seat running on default login (~/.claude) whose seat.toml is updated to a different login:
    // keeps listing the running seat's recorded active_login until stopped, then switches.
    write_skill(
        &sb.user_home().join(".claude/skills"),
        "default-login-skill",
        "---\ndescription: From default login\n---\n",
    );
    sb.call(
        "seat.new",
        json!({"name": "default-runner", "harness": "claude", "dir": &work}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "default-runner", "dir": &work}))
        .unwrap();
    sb.call(
        "seat.update",
        json!({"name": "default-runner", "logins": [&login_a]}),
    )
    .unwrap();
    let while_running_default: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "default-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(while_running_default
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "default-login-skill"));
    assert!(!while_running_default
        .rows
        .iter()
        .any(|r| r.name == "login-a-skill"));

    sb.call("stop", json!({"id": "default-runner"})).unwrap();
    let after_stop_default: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "default-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(after_stop_default
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-a-skill"));
    assert!(!after_stop_default
        .rows
        .iter()
        .any(|r| r.name == "default-login-skill"));

    // Seat configured with default login started with explicit --auth-dir login_b:
    // lists active login_b while running, not default ~/.claude.
    sb.call(
        "seat.new",
        json!({"name": "override-runner", "harness": "claude", "dir": &work}),
    )
    .unwrap();
    sb.call(
        "start",
        json!({
            "seat": "override-runner",
            "dir": &work,
            "sandbox": {"auth_dir": &login_b},
            "auth_explicit": true
        }),
    )
    .unwrap();
    let override_active: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "override-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(override_active
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "login-b-skill"));
    assert!(!override_active
        .rows
        .iter()
        .any(|r| r.name == "default-login-skill"));

    // Default login (~/.claude) symlinked into a forbidden root (~/.ssh/...) -> full
    // forbidden-root policy rejects it and yields zero installed rows (fixed models/efforts only).
    let default_claude = sb.user_home().join(".claude");
    let default_forbidden = sb.user_home().join(".ssh/default-forbidden");
    write_skill(
        &default_forbidden.join("skills"),
        "default-ssh-skill",
        "---\ndescription: SECRET_DEFAULT_FORBIDDEN\n---\n",
    );
    fs::write(
        default_forbidden.join(".claude.json"),
        r#"{"mcpServers":{"default-ssh-mcp":{"command":"/bin/ssh-default"}}}"#,
    )
    .unwrap();
    fs::remove_dir_all(&default_claude).unwrap();
    std::os::unix::fs::symlink(&default_forbidden, &default_claude).unwrap();

    sb.call("stop", json!({"id": "override-runner"})).unwrap();
    let forbidden_default: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "override-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(
        !forbidden_default.rows.iter().any(|r| {
            r.source == ChoiceSource::Harness
                && matches!(r.kind, ChoiceKind::Skill | ChoiceKind::Mcp)
        }),
        "default login resolving to a forbidden root must yield no installed rows: {:?}",
        forbidden_default.rows
    );
    assert!(forbidden_default
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Model && r.name == "opus"));

    // Recorded active_login from a default-login start stays pinned even when ~/.claude is
    // repointed to a different default target while the seat is running: rows come from the
    // recorded active_login (or none if that recorded path is swapped), never the new default.
    let default_v1 = sb.user_home().join(".claude-v1");
    let default_v2 = sb.user_home().join(".claude-v2");
    write_skill(
        &default_v1.join("skills"),
        "recorded-v1-skill",
        "---\ndescription: From recorded v1\n---\n",
    );
    write_skill(
        &default_v2.join("skills"),
        "new-default-v2-skill",
        "---\ndescription: From new default v2\n---\n",
    );
    fs::remove_file(&default_claude).unwrap();
    std::os::unix::fs::symlink(&default_v1, &default_claude).unwrap();

    sb.call(
        "seat.new",
        json!({"name": "alias-runner", "harness": "claude", "dir": &work}),
    )
    .unwrap();
    sb.call("start", json!({"seat": "alias-runner", "dir": &work}))
        .unwrap();

    // Repoint ~/.claude to v2 while alias-runner is still running on recorded active_login v1.
    fs::remove_file(&default_claude).unwrap();
    std::os::unix::fs::symlink(&default_v2, &default_claude).unwrap();

    let after_alias_change: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "alias-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(
        after_alias_change
            .rows
            .iter()
            .any(|r| r.kind == ChoiceKind::Skill && r.name == "recorded-v1-skill"),
        "running seat must keep listing its recorded active_login: {:?}",
        after_alias_change.rows
    );
    assert!(
        !after_alias_change
            .rows
            .iter()
            .any(|r| r.name == "new-default-v2-skill"),
        "running seat must never list the repointed default: {:?}",
        after_alias_change.rows
    );

    // Once stopped, seat.choices resolves the current default (~/.claude -> v2).
    // Stop before touching default_v1 so bwrap's watch_locks on default_v1 cannot race stop.
    sb.call("stop", json!({"id": "alias-runner"})).unwrap();
    let after_alias_stop: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "alias-runner"}))
            .unwrap(),
    )
    .unwrap();
    assert!(after_alias_stop
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Skill && r.name == "new-default-v2-skill"));

    // If a running seat's recorded active_login path itself is replaced by a symlink to v2,
    // fail closed: zero installed rows, never v2. Launch directly (no bwrap watch_locks) so
    // replacing default_v1 tests the running seat deterministically without triggering lock-kill.
    sb.call(
        "seat.new",
        json!({"name": "swapped-recorded", "harness": "claude", "dir": &work}),
    )
    .unwrap();
    let default_v1_canon = fs::canonicalize(&default_v1).unwrap();
    let mut swapped_rec = support::launch_scripted(&sb, "swapped-recorded", "claude");
    swapped_rec.seat = Some("swapped-recorded".parse().unwrap());
    swapped_rec.grants.active_login = Some(default_v1_canon);
    swapped_rec.grants.custom_auth_dir = None;
    Registry::new(sb.paths.clone()).put(&swapped_rec).unwrap();

    fs::remove_dir_all(&default_v1).unwrap();
    std::os::unix::fs::symlink(&default_v2, &default_v1).unwrap();
    assert!(Registry::new(sb.paths.clone())
        .get(&support::agent_id("swapped-recorded"))
        .unwrap()
        .is_some());
    let after_recorded_swap: SeatChoicesResult = serde_json::from_value(
        sb.call("seat.choices", json!({"name": "swapped-recorded"}))
            .unwrap(),
    )
    .unwrap();
    assert!(
        !after_recorded_swap.rows.iter().any(|r| {
            r.source == ChoiceSource::Harness
                && matches!(r.kind, ChoiceKind::Skill | ChoiceKind::Mcp)
        }),
        "swapped recorded active_login must yield no installed rows: {:?}",
        after_recorded_swap.rows
    );
    assert!(after_recorded_swap
        .rows
        .iter()
        .any(|r| r.kind == ChoiceKind::Model && r.name == "opus"));
    sb.call("stop", json!({"id": "swapped-recorded"})).unwrap();
}

#[test]
fn seat_choices_returns_clear_error_when_reply_exceeds_max_line() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    // 150 library skills each with an ~8 KiB description exceeds the 1 MiB wire line limit.
    let body = format!("---\ndescription: {}\n---\n", "x".repeat(8192));
    for i in 0..150 {
        write_skill(&sb.paths.shared_skills(), &format!("skill-{i:03}"), &body);
    }
    sb.call("seat.new", json!({"name": "many"})).unwrap();

    let err = daemon_err(sb.call("seat.choices", json!({"name": "many"})));
    assert_eq!(err.code, code::REFUSED);
    assert_eq!(err.message, "too many choices to list");
}

#[test]
fn seat_choices_marks_deleted_skill_and_mcp_names_as_missing() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);

    write_skill(
        &sb.paths.shared_skills(),
        "vanished-skill",
        "---\ndescription: Soon deleted\n---\n",
    );
    write_mcp(
        &sb.paths.shared_mcps(),
        "vanished-mcp",
        r#"{"command":"/bin/vanished"}"#,
    );
    sb.call(
        "seat.new",
        json!({
            "name": "stale",
            "skills": ["vanished-skill"],
            "mcps": ["vanished-mcp"]
        }),
    )
    .unwrap();

    // Remove both from the library after creation so seat.toml names entries no folder holds.
    fs::remove_dir_all(sb.paths.shared_skills().join("vanished-skill")).unwrap();
    fs::remove_file(sb.paths.shared_mcps().join("vanished-mcp.json")).unwrap();

    let choices: SeatChoicesResult =
        serde_json::from_value(sb.call("seat.choices", json!({"name": "stale"})).unwrap()).unwrap();
    assert!(choices.rows.iter().any(|r| {
        r.kind == ChoiceKind::Skill
            && r.name == "vanished-skill"
            && r.source == ChoiceSource::Missing
            && r.current
            && r.description.is_empty()
    }));
    assert!(choices.rows.iter().any(|r| {
        r.kind == ChoiceKind::Mcp
            && r.name == "vanished-mcp"
            && r.source == ChoiceSource::Missing
            && r.current
            && r.description.is_empty()
    }));
}

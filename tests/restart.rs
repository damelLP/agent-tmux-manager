//! Explicit seat restarts against a private daemon and scripted harnesses.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client;
use atm_core::{address::Address, message::Message, registry::Record};
use atmd::{procid::Held, registry::Registry};
use serde_json::json;
use std::fs;
use std::thread;
use std::time::{Duration, Instant};
use support::{agent_id, Sandbox};

const WAIT: Duration = Duration::from_secs(10);
const FRESH: &str = "Fresh start: read your handover and carry on.";
#[cfg(feature = "codex")]
const NO_CODEX: &str =
    "restart is not available for codex seats yet; use atm stop and atm start --seat";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

fn atm(sb: &Sandbox, args: &[&str]) -> String {
    let out = sb.atm(args);
    assert!(out.status.success(), "atm {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn refused(sb: &Sandbox, args: &[&str], why: &str) {
    let out = sb.atm(args);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        !out.status.success() && err.contains(why),
        "atm {args:?}: {err}"
    );
}

fn record(sb: &Sandbox, id: &str) -> Option<Record> {
    Registry::new(sb.paths.clone()).get(&agent_id(id)).unwrap()
}

fn stored(sb: &Sandbox) -> Vec<Message> {
    fs::read_to_string(sb.paths.log())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn ask(sb: &Sandbox, id: &str, body: &str) -> client::Lines {
    let params = json!({"to": id, "body": body, "wait": true});
    let mut lines = client::open(&sb.paths.socket(), "send", params, WAIT).unwrap();
    lines.next(Some(WAIT)).unwrap().unwrap();
    lines
}

fn answer(lines: &mut client::Lines) -> Message {
    let line = lines.next(Some(WAIT)).unwrap().unwrap();
    serde_json::from_value(line["reply"].clone()).unwrap()
}

fn fresh_notice(sb: &Sandbox, id: &str) -> Message {
    let mut notice = None;
    until("the fresh-start message", || {
        notice = stored(sb)
            .into_iter()
            .find(|m| m.to == Address::Agent(id.into()) && m.body == FRESH);
        notice.is_some()
    });
    let notice = notice.unwrap();
    assert!(notice.notice && notice.from == Address::Agent("atmd".into()));
    until("delivery to the fresh harness", || {
        sb.logged("text").iter().any(|text| text.contains(FRESH))
    });
    notice
}

#[test]
fn self_restart_finishes_the_turn_and_honors_the_current_seat_toml() {
    let harnesses = [
        "claude",
        #[cfg(feature = "pi")]
        "pi",
    ];
    for harness in harnesses {
        let sb = Sandbox::scripted();
        let _daemon = sb.atmd(&[]);
        sb.call(
            "seat.new",
            json!({"name": "worker", "harness": harness, "dir": sb.dir.path()}),
        )
        .unwrap();
        atm(&sb, &["start", "--seat", "worker", "--model", "one-off"]);
        let old = record(&sb, "worker").unwrap();
        let widened = tempfile::tempdir().unwrap();
        assert!(!old.manage);
        assert!(old
            .grants
            .writable
            .iter()
            .all(|path| path != widened.path()));
        let mut lines = ask(
            &sb,
            "worker",
            r#"run "$ATM" restart ; run touch entered; while [ ! -e release ]; do sleep 0.02; done ; say final text before restarting"#,
        );
        until("the calling turn to reach its gate", || {
            sb.dir.path().join("entered").exists()
        });
        assert!(sb
            .logged("ran")
            .iter()
            .any(|line| line.contains("-> 0: restart requested for worker")));
        assert_eq!(record(&sb, "worker").unwrap().launcher, old.launcher);
        refused(&sb, &["restart", "worker"], "already waiting to restart");
        sb.call(
            "seat.update",
            json!({"name": "worker", "manage": true, "model": "fresh-model", "rw_add": [widened.path()]}),
        )
        .unwrap();
        fs::write(
            sb.paths
                .seat_notes(&"worker".parse().unwrap())
                .join("handover.md"),
            "handover for next run",
        )
        .unwrap();
        // No fresh work may be slipped into the old turn once its restart has been requested.
        sb.call(
            "send",
            json!({"to": "worker", "body": "say not in the old turn", "blocker": true}),
        )
        .unwrap();
        fs::write(sb.dir.path().join("release"), "").unwrap();
        let final_text = answer(&mut lines);
        assert!(final_text.final_text && !final_text.notice);
        assert_eq!(final_text.body, "final text before restarting");
        let fresh = fresh_notice(&sb, "worker");
        assert!(final_text.number() < fresh.number());
        let new = record(&sb, "worker").unwrap();
        assert_ne!(new.launcher, old.launcher);
        assert!(Held::open(old.launcher).unwrap().is_none());
        assert!(new.manage && new.model.as_deref() == Some("fresh-model"));
        assert!(new
            .grants
            .writable
            .iter()
            .any(|path| path == widened.path()));
        assert!(sb.paths.agent(&old.id).join("out.1").exists());
        let prompts = sb.logged("text");
        assert!(prompts
            .iter()
            .any(|text| text.contains("handover for next run") && text.contains(FRESH)));
        assert!(!prompts
            .iter()
            .any(|text| text.contains("say not in the old turn")));
    }
}

#[test]
fn named_restart_of_an_idle_seat_is_scoped_to_its_leads_and_people() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    for (name, lead) in [("lead", None), ("peer", None), ("worker", Some("lead"))] {
        sb.call(
            "seat.new",
            json!({"name": name, "lead": lead, "manage": true}),
        )
        .unwrap();
        atm(&sb, &["start", "--seat", name]);
    }
    refused(&sb, &["restart"], "name the seat to restart");
    atm(&sb, &["start", "throwaway"]);
    refused(&sb, &["restart", "throwaway"], "has no seat.toml");

    let old = record(&sb, "worker").unwrap();
    for (id, cmd, why) in [("peer", "worker", "worker"), ("worker", "lead", "lead")] {
        let mut lines = ask(
            &sb,
            id,
            &format!("run \"$ATM\" restart {cmd} 2>&1 ; say checked"),
        );
        assert_eq!(answer(&mut lines).body, "checked");
        let line = format!("restart {cmd} 2>&1 -> 1: atm: {why} is not below you");
        assert!(
            sb.logged("ran").iter().any(|ran| ran.contains(&line)),
            "{line}"
        );
    }
    assert_eq!(record(&sb, "worker").unwrap().launcher, old.launcher);
    let mut lines = ask(&sb, "lead", r#"run "$ATM" restart worker ; say requested"#);
    assert_eq!(answer(&mut lines).body, "requested");
    assert!(sb
        .logged("ran")
        .iter()
        .any(|ran| ran.contains("restart worker -> 0: restart requested for worker")));
    fresh_notice(&sb, "worker");
    let new = record(&sb, "worker").unwrap();
    assert_ne!(new.launcher, old.launcher);
    assert_eq!(new.dir, old.dir);

    let old_peer = record(&sb, "peer").unwrap();
    assert_eq!(
        atm(&sb, &["restart", "peer"]),
        "restart requested for peer\n"
    );
    until("the person's idle restart", || {
        record(&sb, "peer").is_some_and(|new| new.launcher != old_peer.launcher)
    });
}

#[cfg(feature = "codex")]
#[test]
fn restart_refuses_an_unfollowed_current_or_configured_harness_without_stopping() {
    let sb = Sandbox::new();
    let _daemon = sb.atmd(&[]);
    for (id, harness) in [("codex-live", "codex"), ("codex-config", "claude")] {
        sb.call(
            "seat.new",
            json!({"name": id, "harness": "codex", "dir": sb.dir.path()}),
        )
        .unwrap();
        atm(&sb, &["start", "--seat", id, "--harness", harness]);
        let old = record(&sb, id).unwrap();
        assert_eq!(old.harness, harness);
        refused(&sb, &["restart", id], NO_CODEX);
        assert_eq!(record(&sb, id).unwrap().launcher, old.launcher);
        assert!(Held::open(old.launcher).unwrap().is_some());
    }
}

#[cfg(feature = "codex")]
#[test]
fn a_change_to_an_unfollowed_harness_while_waiting_cancels_restart() {
    for exits in [false, true] {
        let sb = Sandbox::scripted();
        let _daemon = sb.atmd(&[]);
        sb.call("seat.new", json!({"name": "worker", "dir": sb.dir.path()}))
            .unwrap();
        atm(&sb, &["start", "--seat", "worker"]);
        let old = record(&sb, "worker").unwrap();
        let ending = if exits { "die" } else { "say final text" };
        let script = format!(
            r#"run "$ATM" restart ; run touch entered; while [ ! -e release ]; do sleep 0.02; done ; {ending}"#
        );
        let mut lines = ask(&sb, "worker", &script);
        until("the pending restart", || {
            sb.dir.path().join("entered").exists()
        });
        sb.call("seat.update", json!({"name": "worker", "harness": "codex"}))
            .unwrap();
        fs::write(sb.dir.path().join("release"), "").unwrap();
        let reply = answer(&mut lines);
        if exits {
            assert!(reply.notice);
            until("the watcher to clean the exited run", || {
                record(&sb, "worker").is_none()
            });
        } else {
            assert_eq!(reply.body, "final text");
        }
        until("the failed restart notice", || {
            stored(&sb)
                .iter()
                .any(|m| m.notice && m.body.contains(NO_CODEX))
        });
        assert_eq!(sb.logged("pid").len(), 1);
        assert!(!stored(&sb).iter().any(|m| m.body == FRESH));
        if !exits {
            assert_eq!(record(&sb, "worker").unwrap().launcher, old.launcher);
            let mut next = ask(&sb, "worker", "say still running");
            assert_eq!(answer(&mut next).body, "still running");
        }
    }
}

#[test]
fn a_failed_restart_leaves_the_seat_stopped_and_notifies_the_requester() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call("seat.new", json!({"name": "worker", "dir": sb.dir.path()}))
        .unwrap();
    atm(&sb, &["start", "--seat", "worker"]);
    let old = record(&sb, "worker").unwrap();
    sb.call(
        "seat.update",
        json!({"name": "worker", "dir": sb.dir.path().join("gone")}),
    )
    .unwrap();
    assert_eq!(
        atm(&sb, &["restart", "worker"]),
        "restart requested for worker\n"
    );
    until("the failure notice", || {
        stored(&sb).iter().any(|m| {
            m.notice
                && m.from == Address::Agent("atmd".into())
                && matches!(m.to, Address::Person(_))
                && m.body
                    .starts_with("Could not restart worker: no such folder:")
        })
    });
    assert!(record(&sb, "worker").is_none());
    assert!(Held::open(old.launcher).unwrap().is_none());
    assert_eq!(sb.logged("pid").len(), 1);
    assert!(!stored(&sb).iter().any(|m| m.body == FRESH));
}

#[test]
fn forbidden_restart_grants_are_private_to_the_daemon_and_owner() {
    let sb = Sandbox::scripted();
    let log = tempfile::NamedTempFile::new().unwrap();
    let _daemon = sb.atmd_with(&[], |cmd| {
        cmd.stderr(log.reopen().unwrap());
    });
    for (name, lead) in [
        ("lead", None),
        ("agent-target", Some("lead")),
        ("owner-target", Some("lead")),
    ] {
        sb.call(
            "seat.new",
            json!({"name": name, "lead": lead, "manage": name == "lead"}),
        )
        .unwrap();
        atm(&sb, &["start", "--seat", name]);
    }
    let forbidden = sb.user_home().join(".ssh/restart-grant");
    fs::create_dir_all(&forbidden).unwrap();
    let alias = sb.dir.path().join("grant-alias");
    std::os::unix::fs::symlink(&forbidden, &alias).unwrap();
    for name in ["agent-target", "owner-target"] {
        fs::write(
            sb.paths.seat_config(&name.parse().unwrap()),
            format!(
                "lead = 'lead'\ndir = '{}'\n[sandbox]\nro = ['{}']\n",
                sb.dir.path().display(),
                alias.display()
            ),
        )
        .unwrap();
    }
    let mut turn = ask(
        &sb,
        "lead",
        r#"run "$ATM" restart agent-target ; say requested"#,
    );
    assert_eq!(answer(&mut turn).body, "requested");
    atm(&sb, &["restart", "owner-target"]);
    let mut agent = None;
    let mut owner = None;
    until("both failed restart notices", || {
        let messages = stored(&sb);
        agent = messages
            .iter()
            .find(|m| m.notice && m.body.starts_with("Could not restart agent-target:"))
            .cloned();
        owner = messages
            .into_iter()
            .find(|m| m.notice && m.body.starts_with("Could not restart owner-target:"));
        agent.is_some() && owner.is_some()
    });
    let agent = agent.unwrap();
    assert_eq!(agent.to, Address::Agent("lead".into()));
    assert_eq!(
        agent.body,
        "Could not restart agent-target: ask the owner to check the atmd log"
    );
    let owner = owner.unwrap();
    assert!(matches!(owner.to, Address::Person(_)));
    let detail = owner
        .body
        .strip_prefix("Could not restart owner-target: ")
        .unwrap();
    assert!(
        detail.starts_with(&format!("forbidden mount path {}:", forbidden.display())),
        "{detail}"
    );
    let log = fs::read_to_string(log.path()).unwrap();
    let expected = format!("atmd: seat 'agent-target' refused: {detail}");
    assert_eq!(
        log.lines().filter(|line| *line == expected).count(),
        1,
        "{log}"
    );
    assert!(record(&sb, "agent-target").is_none());
    assert!(record(&sb, "owner-target").is_none());
}

#[test]
fn stop_can_supersede_a_pending_restart() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call("seat.new", json!({"name": "worker", "dir": sb.dir.path()}))
        .unwrap();
    atm(&sb, &["start", "--seat", "worker"]);
    let mut turn = ask(
        &sb,
        "worker",
        r#"run "$ATM" restart ; run touch entered ; work 30000 ; say never"#,
    );
    until("the calling turn to ask for a restart", || {
        sb.dir.path().join("entered").exists()
    });
    assert_eq!(atm(&sb, &["stop", "worker"]), "worker stopped\n");
    assert!(answer(&mut turn).notice);
    until("the restart to be canceled", || {
        stored(&sb).iter().any(|m| {
            m.notice
                && m.to == Address::Agent("worker".into())
                && m.body.starts_with("Could not restart worker:")
        })
    });
    assert!(record(&sb, "worker").is_none());
    assert_eq!(sb.logged("pid").len(), 1);
}

#[test]
fn an_exit_during_a_pending_restart_does_not_race_its_watcher() {
    let sb = Sandbox::scripted();
    let _daemon = sb.atmd(&[]);
    sb.call("seat.new", json!({"name": "worker", "dir": sb.dir.path()}))
        .unwrap();
    atm(&sb, &["start", "--seat", "worker"]);
    let old = record(&sb, "worker").unwrap();
    let mut lines = ask(&sb, "worker", r#"run "$ATM" restart ; die"#);
    assert!(answer(&mut lines).notice);
    fresh_notice(&sb, "worker");
    assert_ne!(record(&sb, "worker").unwrap().launcher, old.launcher);
}

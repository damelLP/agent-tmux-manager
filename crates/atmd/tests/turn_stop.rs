//! A seat's turn that dies on a provider error tells the seat's manager once.
//! Real connection handler, registry and organisation log; no model, tmux,
//! sleeps or polling: every wait is a ping round trip or a committed row.
//!
//! Captured: pi 1.5.2, 2026-11-25, sealed private-tmux TUI against a loopback
//! fake provider, pi-atm socket tap (the adapter's
//! `pi_atm_settle_frames_1.5.2.jsonl`). Routing ids and the pid are rewritten
//! for this private test.
#![allow(clippy::unwrap_used, clippy::expect_used)] // test fixture helpers only
use atm_org::*;
use atmd::{
    org::{EventWatch, OrgHandle},
    registry::spawn_registry,
    server::{
        methods::{router, MethodServices},
        ConnectionHandler,
    },
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::RwLock,
};
use tokio_util::sync::CancellationToken;

const FRAMES: &str =
    include_str!("../../atm-pi-adapter/tests/fixtures/pi_atm_settle_frames_1.5.2.jsonl");
const GUARD: Duration = Duration::from_secs(60); // hang guard only

/// The captured `agent_settled` frame of one stub scenario, as pi-atm
/// `version` sent it, addressed to the build seat's session and pane.
fn settle(version: &str, scenario: &str) -> Value {
    let row = FRAMES
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|row| row["pi_atm"] == version && row["scenario"] == scenario)
        .unwrap_or_else(|| panic!("no captured {version} frame for {scenario}"));
    let mut data = row["data"].clone();
    data["pid"] = json!(std::process::id());
    data["session_id"] = json!("s");
    data["tmux_pane"] = json!("%1");
    json!({"protocol_version": {"major": 1, "minor": 0}, "type": "pi_event", "data": data})
}

/// A project with a lead and a build seat whose role file names the lead as
/// its manager, and the build seat's pi-atm connection.
struct Rig {
    org: OrgHandle,
    rows: EventWatch,
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
    seq: u64,
    cancel: CancellationToken,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

impl Rig {
    async fn new() -> Self {
        let (state, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let roles = project.path().join(".atm/roles");
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(
            roles.join("build.md"),
            "+++\nharness='pi'\nmanager='lead'\n+++\nBuild.\n",
        )
        .unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(state.path().into(), cancel.clone()).await;
        let now = chrono::Utc::now();
        for command in [
            OrgCommand::RegisterProject {
                project_id: "p".parse().unwrap(),
                root: project.path().to_str().unwrap().into(),
                move_root: false,
            },
            OrgCommand::Adopt {
                agent_id: "p/lead".parse().unwrap(),
                pane: "%0".into(),
                session_id: Some("lead-session".into()),
            },
            OrgCommand::Adopt {
                agent_id: "p/build".parse().unwrap(),
                pane: "%1".into(),
                session_id: Some("s".into()),
            },
        ] {
            org.execute(command, now).await.unwrap();
        }
        let rows = org
            .watch(vec!["msg.sent".into()], org.status().unwrap())
            .unwrap();
        let registry = spawn_registry();
        let (ours, peer) = tokio::net::UnixStream::pair().unwrap();
        let (read, write) = ours.into_split();
        let handler = ConnectionHandler::new(
            read,
            write,
            registry.clone(),
            Arc::new(RwLock::new(HashMap::new())),
            1,
            cancel.clone(),
            Arc::new(router(MethodServices::new(registry)).unwrap()),
        )
        .with_org(org.clone());
        tokio::spawn(handler.run());
        let (read, write) = peer.into_split();
        let mut rig = Self {
            org,
            rows,
            read: BufReader::new(read),
            write,
            seq: 0,
            cancel,
            _dirs: (state, project),
        };
        rig.line(&serde_json::to_string(&atm_protocol::ClientMessage::connect(None)).unwrap())
            .await;
        rig.reply().await;
        rig
    }

    async fn line(&mut self, line: &str) {
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn reply(&mut self) -> Value {
        let mut line = String::new();
        tokio::time::timeout(GUARD, self.read.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Sends the frames; returns once the handler has taken every one of them.
    async fn feed(&mut self, frames: &[Value]) {
        for frame in frames {
            self.line(&frame.to_string()).await;
        }
        self.seq += 1;
        let ping = serde_json::to_string(&atm_protocol::ClientMessage::ping(self.seq)).unwrap();
        self.line(&ping).await;
        assert_eq!(self.reply().await["seq"], self.seq);
    }

    /// The next committed message row.
    async fn next_note(&mut self) -> Value {
        let row = tokio::time::timeout(GUARD, self.rows.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        row.body.clone()
    }

    /// Every provider-error note in the committed state.
    async fn notes(&self) -> Vec<String> {
        let state = self.org.snapshot().await.unwrap();
        state
            .messages()
            .filter(|m| m.content.body.contains("provider error"))
            .map(|m| m.content.body.clone())
            .collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn note(class: &str) -> String {
    format!("p/build's turn ended on a provider error ({class}); the seat is idle and will not continue by itself.")
}

// Break caught: a content-flag stop that only turns the row idle, so the seat
// sits until somebody looks (the 48 to 65 minute stalls).
#[tokio::test]
async fn a_content_flag_stop_sends_the_seats_manager_one_note() {
    let mut rig = Rig::new().await;
    rig.feed(&[settle("0.6.1", "flag")]).await;
    let row = rig.next_note().await;
    assert_eq!(row["from"], "system");
    assert_eq!(row["to"], "p/lead");
    assert_eq!(row["kind"], "note");
    assert_eq!(row["body"], note("content_flag"));
    assert_eq!(rig.notes().await, [note("content_flag")]);
}

// Break caught: one note per failed run, so each queued message delivered to a
// seat at its usage limit sends the manager another note; and an episode that
// never ends, so a later failure after a good turn stays silent.
#[tokio::test]
async fn repeated_error_stops_send_one_note_until_a_clean_stop() {
    let mut rig = Rig::new().await;
    rig.feed(&[
        settle("0.6.1", "limit"),
        settle("0.6.1", "quota"),
        settle("0.6.1", "t500all"),
        settle("0.6.1", "flag"),
    ])
    .await;
    assert_eq!(rig.next_note().await["body"], note("limit"));
    // The worker takes stops in order: once the note after the clean stop is
    // committed, the three repeats before it have been decided.
    rig.feed(&[settle("0.6.1", "ok"), settle("0.6.1", "t500all")])
        .await;
    assert_eq!(rig.next_note().await["body"], note("transient"));
    assert_eq!(rig.notes().await, [note("limit"), note("transient")]);
}

// Break caught: a note for a retry pi recovered from, for the operator's own
// Escape, or for an older pi-atm that says nothing about the stop.
#[tokio::test]
async fn a_recovered_retry_an_abort_and_an_old_forwarder_send_no_note() {
    let mut rig = Rig::new().await;
    rig.feed(&[
        settle("0.6.1", "t500x1"),
        settle("0.6.1", "reset1"),
        settle("0.6.1", "hold"),
        settle("0.6.0", "flag"),
    ])
    .await;
    // Sentinel: the first note committed is the later quota stop's own. A note
    // for any stop above would come first, or take this one's place.
    rig.feed(&[settle("0.6.1", "quota")]).await;
    assert_eq!(rig.next_note().await["body"], note("limit"));
    assert_eq!(rig.notes().await, [note("limit")]);
}

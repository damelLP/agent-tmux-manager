//! The stand-in over its socket, as `atm chat` reaches it.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

use atm_cli::client::{self, CallError};
use atm_core::paths::Paths;
use atm_core::seat::{SeatConfig, SeatView};
use atm_protocol::{
    code, Answer, ChoiceKind, ChoiceSource, Ended, Interrupted, MeResult, SeatChoicesResult, Sent,
    StatusLine, StopResult, TraceLine, TurnEnd, UsageRow, Work,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WAIT: Duration = Duration::from_secs(5);

struct StandIn {
    child: Child,
    socket: PathBuf,
    _home: tempfile::TempDir,
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start() -> StandIn {
    let home = tempfile::tempdir().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_atm-standin"))
        .env("ATM_CORE_HOME", home.path())
        .env("USER", "tester")
        .env("ATM_STANDIN_BEAT_MS", "30")
        .env("ATM_STANDIN_HOLD_MS", "400")
        .spawn()
        .unwrap();
    let socket = Paths::at(home.path()).socket();
    let deadline = Instant::now() + WAIT;
    while client::call(&socket, "me", json!({}), WAIT).is_err() {
        assert!(Instant::now() < deadline, "the stand-in did not come up");
        thread::sleep(Duration::from_millis(20));
    }
    StandIn {
        child,
        socket,
        _home: home,
    }
}

fn status(s: &StandIn) -> StatusLine {
    serde_json::from_value(client::call(&s.socket, "status", json!({}), WAIT).unwrap()).unwrap()
}

#[test]
fn refuses_to_run_without_a_private_home() {
    let out = Command::new(env!("CARGO_BIN_EXE_atm-standin"))
        .env_remove("ATM_CORE_HOME")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ATM_CORE_HOME"));
}

#[test]
fn usage_has_example_logins_windows_and_a_failure() {
    let s = start();
    let seconds = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    };
    let before = seconds();
    let rows: Vec<UsageRow> =
        serde_json::from_value(client::call(&s.socket, "usage", json!({}), WAIT).unwrap()).unwrap();
    let after = seconds();
    let logins = |harness| {
        rows.iter()
            .filter(|r| r.harness == harness)
            .filter_map(|r| r.login.as_deref())
            .collect::<BTreeSet<_>>()
    };
    assert_eq!(logins("claude").len(), 2);
    assert_eq!(logins("openai").len(), 1);
    assert_eq!(rows.len(), 7);
    assert!(rows.iter().any(|r| r.window.as_deref() == Some("7d all")));
    assert!(rows.iter().any(|r| r.window.as_deref() == Some("7d")));
    let binding: Vec<_> = rows.iter().filter(|r| r.binding).collect();
    assert_eq!(binding.len(), 1);
    let row = binding[0];
    assert_eq!(row.used_percent, Some(96.0));
    assert_eq!(row.window.as_deref(), Some("5h"));
    assert!(((before + 1200)..=(after + 1200)).contains(&row.resets_at.unwrap()));
    let failed: Vec<_> = rows.iter().filter(|r| r.error.is_some()).collect();
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0].login.is_some()
            && failed[0].window.is_none()
            && failed[0].resets_at.is_none()
            && failed[0].used_percent.is_none()
    );
}

#[test]
fn demo_profiles_have_skills_an_offline_seat_and_an_agent_without_a_seat() {
    let s = start();
    let read = |name: &str| client::call(&s.socket, "seat.show", json!({ "name": name }), WAIT);
    let reviewer: SeatView = serde_json::from_value(read("reviewer").unwrap()).unwrap();
    assert_eq!(reviewer.skills[0].name, "code-review");
    assert_eq!(reviewer.mcps[0].name, "pull-requests");
    assert!(reviewer.running && !reviewer.sandbox.offline);
    let builder: SeatView = serde_json::from_value(read("builder-i12").unwrap()).unwrap();
    assert!(builder.sandbox.offline);
    for agent in status(&s).agents {
        let manages = matches!(agent.id.as_str(), "chief" | "core" | "ux");
        assert_eq!(agent.manage, manages, "{}", agent.id);
        if agent.id != "pi-1" {
            let seat: SeatView = serde_json::from_value(read(&agent.id).unwrap()).unwrap();
            assert_eq!(agent.manage, seat.manage, "{}", agent.id);
        }
    }
    assert!(matches!(read("pi-1"), Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND));
}

#[test]
fn seat_choices_covers_all_kinds_sources_and_current_markers() {
    let s = start();
    let choices =
        |name: &str| client::call(&s.socket, "seat.choices", json!({ "name": name }), WAIT);

    let reviewer: SeatChoicesResult = serde_json::from_value(choices("reviewer").unwrap()).unwrap();
    let has = |kind, name, source, current| {
        reviewer
            .rows
            .iter()
            .any(|r| r.kind == kind && r.name == name && r.source == source && r.current == current)
    };
    assert!(has(
        ChoiceKind::Skill,
        "local-notes",
        ChoiceSource::Seat,
        false
    ));
    assert!(has(
        ChoiceKind::Skill,
        "handover",
        ChoiceSource::Default,
        false
    ));
    assert!(has(
        ChoiceKind::Skill,
        "code-review",
        ChoiceSource::Library,
        true
    ));
    assert!(has(
        ChoiceKind::Skill,
        "release-notes",
        ChoiceSource::Library,
        true
    ));
    assert!(has(
        ChoiceKind::Skill,
        "sql-migrations",
        ChoiceSource::Library,
        false
    ));
    assert!(has(
        ChoiceKind::Skill,
        "commit-helper",
        ChoiceSource::Harness,
        false
    ));
    assert!(has(
        ChoiceKind::Mcp,
        "local-docs",
        ChoiceSource::Seat,
        false
    ));
    assert!(has(
        ChoiceKind::Mcp,
        "pull-requests",
        ChoiceSource::Library,
        true
    ));
    assert!(has(
        ChoiceKind::Mcp,
        "issue-tracker",
        ChoiceSource::Library,
        false
    ));
    assert!(has(
        ChoiceKind::Mcp,
        "harness-docs",
        ChoiceSource::Harness,
        false
    ));
    assert!(has(
        ChoiceKind::Model,
        "claude-opus-5-5",
        ChoiceSource::Harness,
        true
    ));
    assert!(has(
        ChoiceKind::Model,
        "claude-fable-5-2",
        ChoiceSource::Harness,
        false
    ));
    assert!(has(ChoiceKind::Effort, "high", ChoiceSource::Harness, true));
    assert!(has(ChoiceKind::Effort, "low", ChoiceSource::Harness, false));
    assert_eq!(reviewer.harness.as_deref(), Some("claude"));
    assert_eq!(reviewer.live, [ChoiceKind::Model, ChoiceKind::Effort]);

    let builder: SeatChoicesResult =
        serde_json::from_value(choices("builder-i12").unwrap()).unwrap();
    assert_eq!(builder.harness.as_deref(), Some("codex"));
    assert!(!builder
        .rows
        .iter()
        .any(|r| r.source == ChoiceSource::Harness));
    assert!(builder.live.is_empty());
    assert!(builder.rows.iter().any(|r| {
        r.kind == ChoiceKind::Model
            && r.name == "gpt-5.6-luna"
            && r.source == ChoiceSource::Seat
            && r.current
    }));

    let reporter: SeatChoicesResult = serde_json::from_value(choices("reporter").unwrap()).unwrap();
    assert_eq!(reporter.harness.as_deref(), Some("pi"));
    assert!(reporter.live.is_empty());

    // Stopping a running Claude seat clears its live kinds.
    client::call(&s.socket, "stop", json!({ "id": "ux" }), WAIT).unwrap();
    let ux: SeatChoicesResult = serde_json::from_value(choices("ux").unwrap()).unwrap();
    assert!(ux.live.is_empty());

    assert!(matches!(choices("pi-1"), Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND));
}

#[test]
fn seat_update_writes_model_effort_skills_and_mcps_for_show_and_choices() {
    let s = start();
    let path = Paths::at(s._home.path()).seat_config(&"reviewer".parse().unwrap());
    let read_disk = || toml::from_str::<SeatConfig>(&fs::read_to_string(&path).unwrap()).unwrap();
    let show = || {
        serde_json::from_value::<SeatView>(
            client::call(&s.socket, "seat.show", json!({"name": "reviewer"}), WAIT).unwrap(),
        )
        .unwrap()
    };
    let choices = || {
        serde_json::from_value::<SeatChoicesResult>(
            client::call(&s.socket, "seat.choices", json!({"name": "reviewer"}), WAIT).unwrap(),
        )
        .unwrap()
    };

    let updated: SeatView = serde_json::from_value(
        client::call(
            &s.socket,
            "seat.update",
            json!({
                "name": "reviewer",
                "model": "claude-fable-5-2",
                "effort": "low",
                "skills": ["sql-migrations"],
                "mcps": ["issue-tracker"],
            }),
            WAIT,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(updated.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(updated.effort.as_deref(), Some("low"));
    assert_eq!(
        updated
            .skills
            .iter()
            .map(|k| k.name.as_str())
            .collect::<Vec<_>>(),
        ["sql-migrations"]
    );
    assert_eq!(
        updated
            .mcps
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        ["issue-tracker"]
    );

    let disk = read_disk();
    assert_eq!(disk.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(disk.effort.as_deref(), Some("low"));
    assert_eq!(disk.skills, ["sql-migrations"]);
    assert_eq!(disk.mcps, ["issue-tracker"]);

    let shown = show();
    assert_eq!(shown.model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(shown.effort.as_deref(), Some("low"));

    let after = choices();
    let current = |kind, name| {
        after
            .rows
            .iter()
            .find(|r| r.kind == kind && r.name == name)
            .map(|r| r.current)
    };
    assert_eq!(current(ChoiceKind::Model, "claude-fable-5-2"), Some(true));
    assert_eq!(current(ChoiceKind::Model, "claude-opus-5-5"), Some(false));
    assert_eq!(current(ChoiceKind::Effort, "low"), Some(true));
    assert_eq!(current(ChoiceKind::Effort, "high"), Some(false));
    assert_eq!(current(ChoiceKind::Skill, "sql-migrations"), Some(true));
    assert_eq!(current(ChoiceKind::Skill, "code-review"), Some(false));
    assert_eq!(current(ChoiceKind::Mcp, "issue-tracker"), Some(true));
    assert_eq!(current(ChoiceKind::Mcp, "pull-requests"), Some(false));

    // Skill/MCP names present in the seat file but absent from standin's demo lists come back as `missing`.
    client::call(
        &s.socket,
        "seat.update",
        json!({"name": "reviewer", "skills": ["gone-skill"], "mcps": ["gone-mcp"]}),
        WAIT,
    )
    .unwrap();
    let with_missing = choices();
    assert!(with_missing.rows.iter().any(|r| {
        r.kind == ChoiceKind::Skill
            && r.name == "gone-skill"
            && r.source == ChoiceSource::Missing
            && r.current
            && r.description.is_empty()
    }));
    assert!(with_missing.rows.iter().any(|r| {
        r.kind == ChoiceKind::Mcp
            && r.name == "gone-mcp"
            && r.source == ChoiceSource::Missing
            && r.current
            && r.description.is_empty()
    }));

    // Clearing model and lists updates seat.toml, seat.show and seat.choices.
    let cleared: SeatView = serde_json::from_value(
        client::call(
            &s.socket,
            "seat.update",
            json!({"name": "reviewer", "model": null, "skills": [], "mcps": []}),
            WAIT,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(cleared.model.is_none());
    assert!(cleared.skills.is_empty() && cleared.mcps.is_empty());
    assert_eq!(cleared.effort.as_deref(), Some("low"));
    let after_clear = choices();
    assert!(after_clear
        .rows
        .iter()
        .filter(|r| matches!(
            r.kind,
            ChoiceKind::Model | ChoiceKind::Skill | ChoiceKind::Mcp
        ))
        .all(|r| !r.current));

    // Unsupported fields and invalid model/effort values are refused.
    for bad in [
        json!({"name": "reviewer", "summary": "nope"}),
        json!({"name": "reviewer"}),
        json!({"name": "reviewer", "model": "--bad"}),
        json!({"name": "reviewer", "effort": ""}),
    ] {
        assert!(matches!(
            client::call(&s.socket, "seat.update", bad, WAIT),
            Err(CallError::Daemon(e)) if e.code == code::INVALID_PARAMS
        ));
    }
}

#[test]
fn show_update_and_status_read_seat_configs_from_disk() {
    let s = start();
    let path = Paths::at(s._home.path()).seat_config(&"ux".parse().unwrap());
    let read = || toml::from_str::<SeatConfig>(&fs::read_to_string(&path).unwrap()).unwrap();
    let show = || client::call(&s.socket, "seat.show", json!({"name": "ux"}), WAIT);
    let update = || {
        client::call(
            &s.socket,
            "seat.update",
            json!({"name": "ux", "section": "via RPC"}),
            WAIT,
        )
    };
    let mut statuses = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let mut next = || {
        serde_json::from_value::<StatusLine>(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap()
    };
    assert_eq!(next().section_names["ux"], "design");
    let mut cfg = read();
    assert_eq!(cfg.section.as_deref(), Some("design"));
    cfg.summary = "edited outside the stand-in".into();
    cfg.section = Some("via disk".into());
    cfg.manage = false;
    fs::write(&path, toml::to_string_pretty(&cfg).unwrap()).unwrap();

    let seat: SeatView = serde_json::from_value(show().unwrap()).unwrap();
    assert_eq!(
        (&seat.summary, seat.section.as_deref(), seat.manage),
        (&cfg.summary, Some("via disk"), false)
    );
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(
            Instant::now() < deadline,
            "status did not see the on-disk edit"
        );
        let line = next();
        if line
            .section_names
            .get("ux")
            .is_some_and(|name| name == "via disk")
        {
            let ux = line.agents.iter().find(|agent| agent.id == "ux").unwrap();
            assert_eq!(ux.summary, cfg.summary);
            assert!(!ux.manage);
            break;
        }
    }
    update().unwrap();
    assert_eq!(
        (read().summary, read().section.as_deref()),
        (cfg.summary, Some("via RPC"))
    );

    fs::write(&path, "managge = true\n").unwrap();
    for reply in [show(), update()] {
        assert!(
            matches!(reply, Err(CallError::Daemon(e)) if e.code == code::INVALID_PARAMS && e.message.contains("managge"))
        );
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "managge = true\n");
}

#[test]
fn speaks_the_protocol() {
    let s = start();
    let me: MeResult =
        serde_json::from_value(client::call(&s.socket, "me", json!({}), WAIT).unwrap()).unwrap();
    assert_eq!(
        me,
        MeResult::Person {
            address: "@tester".into(),
            unboxed: false,
        }
    );
    assert_eq!(status(&s).agents.len(), 9);

    // A waiting send to an idle agent: the first line, then its final text.
    let mut lines = client::open(
        &s.socket,
        "send",
        json!({"to": "pi-1", "body": "hi", "wait": true}),
        WAIT,
    )
    .unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert!(sent.waiting);
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let reply = answer.reply.unwrap();
    assert!(reply.final_text && reply.reply_to == Some(sent.id));

    // Interrupt: the trace says who, and the agent stays listed and idle.
    let mut trace = client::open(
        &s.socket,
        "trace",
        json!({"id": "reviewer", "follow": true}),
        WAIT,
    )
    .unwrap();
    let r: Interrupted = serde_json::from_value(
        client::call(&s.socket, "interrupt", json!({"id": "reviewer"}), WAIT).unwrap(),
    )
    .unwrap();
    assert!(r.held_until.is_some());
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "no interrupted line");
        let line: TraceLine =
            serde_json::from_value(trace.next(Some(WAIT)).unwrap().unwrap()).unwrap();
        if let TraceLine::Ended(TurnEnd {
            how: Ended::Interrupted { by },
            ..
        }) = line
        {
            assert_eq!(by.to_string(), "@tester");
            break;
        }
    }
    let reviewer = status(&s)
        .agents
        .into_iter()
        .find(|a| a.id == "reviewer")
        .unwrap();
    assert_eq!(reviewer.work, Work::Idle);
    assert!(reviewer.hold.is_some());

    // Refusals come back as plain errors.
    match client::call(&s.socket, "interrupt", json!({"id": "builder-i12"}), WAIT) {
        Err(CallError::Daemon(e)) => assert!(
            e.message.contains("codex cannot end a turn"),
            "{}",
            e.message
        ),
        other => panic!("{other:?}"),
    }
}

#[test]
fn section_names_can_be_changed_and_clear_on_the_status_stream() {
    let s = start();
    let mut statuses = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let mut next = || {
        serde_json::from_value::<StatusLine>(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap()
    };
    assert_eq!(next().section_names["ux"], "design");
    let show = || {
        serde_json::from_value::<SeatView>(
            client::call(&s.socket, "seat.show", json!({"name": "ux"}), WAIT).unwrap(),
        )
        .unwrap()
    };
    assert_eq!(show().section.as_deref(), Some("design"));
    let update = |name, section| {
        client::call(
            &s.socket,
            "seat.update",
            json!({"name": name, "section": section}),
            WAIT,
        )
    };
    let view: SeatView =
        serde_json::from_value(update("ux", json!(" Studio Work ")).unwrap()).unwrap();
    assert_eq!(view.section.as_deref(), Some("Studio Work"));
    assert_eq!(show().section, view.section);
    let end = Instant::now() + WAIT;
    while next()
        .section_names
        .get("ux")
        .is_none_or(|name| name != "Studio Work")
    {
        assert!(Instant::now() < end);
    }

    assert!(
        matches!(update("ux", json!("x".repeat(41))), Err(CallError::Daemon(e)) if e.message.contains("at most 40 characters"))
    );
    assert!(
        matches!(update("pi-1", json!("not a seat")), Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND)
    );
    assert!(
        matches!(update("ux", json!("two\nlines")), Err(CallError::Daemon(e)) if e.message.contains("must be one line"))
    );
    assert_eq!(status(&s).section_names["ux"], "Studio Work");
    client::call(&s.socket, "stop", json!({"id": "ux"}), WAIT).unwrap();
    assert_eq!(
        status(&s).section_names["ux"],
        "Studio Work",
        "a stopped seat keeps its name"
    );
    let stopped = show();
    assert!(!stopped.running && stopped.manage);
    assert_eq!(stopped.section.as_deref(), Some("Studio Work"));
    let clear: SeatView = serde_json::from_value(update("ux", json!("")).unwrap()).unwrap();
    assert!(clear.section.is_none() && !clear.running);
    assert!(show().section.is_none());
    let end = Instant::now() + WAIT;
    while next().section_names.contains_key("ux") {
        assert!(Instant::now() < end);
    }
    update("ux", json!("another name")).unwrap();
    assert_eq!(status(&s).section_names["ux"], "another name");
    update("ux", json!(null)).unwrap();
    assert!(!status(&s).section_names.contains_key("ux"));
}

#[test]
fn stop_removes_the_agent_and_answers_waiting_senders() {
    let s = start();
    let mut lines = client::open(
        &s.socket,
        "send",
        json!({"to": "designer3", "body": "still waiting", "wait": true}),
        WAIT,
    )
    .unwrap();
    let sent: Sent = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let mut statuses = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let before: StatusLine =
        serde_json::from_value(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    assert!(before.agents.iter().any(|a| a.id == "designer3"));

    let stop = |id| client::call(&s.socket, "stop", json!({"id": id}), WAIT);
    let result: StopResult = serde_json::from_value(stop("designer3").unwrap()).unwrap();
    assert_eq!(result.id, "designer3");
    assert!(result.was_running && result.schedules.is_none());
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "no updated status after stop");
        let after: StatusLine =
            serde_json::from_value(statuses.next(Some(WAIT)).unwrap().unwrap()).unwrap();
        if !after.agents.iter().any(|a| a.id == "designer3") {
            assert_eq!(after.agents.len(), before.agents.len() - 1);
            break;
        }
    }
    let answer: Answer = serde_json::from_value(lines.next(Some(WAIT)).unwrap().unwrap()).unwrap();
    let notice = answer.reply.unwrap();
    assert!(notice.notice && notice.reply_to == Some(sent.id));
    assert_eq!(notice.body, "designer3 stopped before answering");
    assert!(matches!(stop("designer3"), Err(CallError::Daemon(e)) if e.code == code::NOT_FOUND));
}

#[test]
fn a_follower_that_stops_reading_delays_nobody() {
    let s = start();
    // Opened and never read, while the agents keep the status changing.
    let _stuck = client::open(&s.socket, "status", json!({"follow": true}), WAIT).unwrap();
    let _stuck_trace = client::open(
        &s.socket,
        "trace",
        json!({"id": "builder-i12", "follow": true, "turns": 9}),
        WAIT,
    )
    .unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let asked = Instant::now();
        status(&s);
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "a call took {:?}",
            asked.elapsed()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

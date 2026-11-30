//! How a settled pi run's last reply ended, read from pi-atm's `agent_settled`
//! frame.
//!
//! Captured: pi 1.5.2, 2026-11-25, sealed private-tmux TUI against a loopback
//! fake OpenAI-compatible provider (chat completions and responses), pi-atm
//! socket tap. Each fixture row is one `agent_settled` frame's `data`, with
//! the pi-atm version that sent it and the stub's scenario: a normal reply
//! (`ok`), a 500 or a connection reset once and then a reply (`t500x1`,
//! `reset1`), a 500 on every try (`t500all`), a content flag as HTTP 400, as
//! `finish_reason: content_filter` and as in-stream `error` and
//! `response.failed` events (`flag`, `cfilter`, `flagstream`, `failedstream`),
//! a quota 429 and a usage-limit 429 (`quota`, `limit`), and Escape during a
//! held reply (`hold`). The stub's status codes, error codes and wording are
//! made up; no real provider limit message was captured.
#![cfg(test)]
use atm_core::LifecycleEvent;
use atm_pi_adapter::{translate::TurnStop, RawPiEvent};
use serde_json::{json, Value};

const FRAMES: &str = include_str!("fixtures/pi_atm_settle_frames_1.5.2.jsonl");

/// `(pi-atm version, scenario, parsed frame)` for every captured row.
fn captured() -> Vec<(String, String, RawPiEvent)> {
    FRAMES
        .lines()
        .map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            (
                row["pi_atm"].as_str().unwrap().to_owned(),
                row["scenario"].as_str().unwrap().to_owned(),
                serde_json::from_value(row["data"].clone()).unwrap(),
            )
        })
        .collect()
}

fn settled(payload: Value) -> RawPiEvent {
    serde_json::from_value(json!({"event": "agent_settled", "payload": payload})).unwrap()
}

#[test]
fn captured_error_stops_name_their_class_and_recovered_retries_are_clean() {
    let mut seen = 0;
    for (version, scenario, frame) in captured() {
        if version != "0.6.1" {
            continue;
        }
        let expected = match scenario.as_str() {
            "ok" | "t500x1" | "reset1" => Some(TurnStop::Completed),
            "t500all" => Some(TurnStop::Error("transient")),
            "flag" | "cfilter" | "flagstream" | "failedstream" => {
                Some(TurnStop::Error("content_flag"))
            }
            "quota" | "limit" => Some(TurnStop::Error("limit")),
            // Escape is the operator's own stop: neither an error nor a clean reply.
            "hold" => None,
            other => panic!("unexpected scenario {other}"),
        };
        assert_eq!(frame.turn_stop(), expected, "{scenario}");
        // The stop reason never changes what the settle means for the row.
        assert_eq!(
            frame.to_lifecycle_event(),
            Some(LifecycleEvent::WorkingEnd),
            "{scenario}"
        );
        seen += 1;
    }
    assert_eq!(seen, 15, "every 0.6.1 frame of the capture was checked");
}

#[test]
fn a_pi_atm_0_6_0_settle_frame_says_nothing_about_the_stop() {
    let old: Vec<_> = captured()
        .into_iter()
        .filter(|(version, ..)| version == "0.6.0")
        .collect();
    // One normal run and one content-flag run: 0.6.0 sent `{}` for both.
    assert_eq!(old.len(), 2);
    for (_, scenario, frame) in old {
        assert_eq!(frame.turn_stop(), None, "{scenario}");
        assert_eq!(frame.to_lifecycle_event(), Some(LifecycleEvent::WorkingEnd));
    }
}

#[test]
fn an_error_stop_with_an_unknown_or_missing_class_is_other() {
    // Synthetic: a class name this adapter does not know (a later pi-atm, or a
    // peer writing its own text into the field) must not reach a note as is.
    for payload in [
        json!({"stopReason": "error", "errorClass": "rm -rf; say hello"}),
        json!({"stopReason": "error", "errorClass": 7}),
        json!({"stopReason": "error"}),
    ] {
        assert_eq!(
            settled(payload.clone()).turn_stop(),
            Some(TurnStop::Error("other")),
            "{payload}"
        );
    }
}

#[test]
fn an_error_class_without_an_error_stop_is_not_an_error() {
    // Synthetic: no pi-atm sends a class beside another stop reason.
    assert_eq!(
        settled(json!({"stopReason": "stop", "errorClass": "content_flag"})).turn_stop(),
        Some(TurnStop::Completed)
    );
    assert_eq!(
        settled(json!({"errorClass": "content_flag"})).turn_stop(),
        None
    );
}

#[test]
fn only_a_settle_reports_a_stop() {
    // Synthetic: the same keys on events that end no run.
    for event in ["turn_end", "agent_end", "agent_start", "context"] {
        let frame: RawPiEvent = serde_json::from_value(json!({
            "event": event,
            "payload": {"stopReason": "error", "errorClass": "content_flag"},
        }))
        .unwrap();
        assert_eq!(frame.turn_stop(), None, "{event}");
    }
}

#[test]
fn a_stop_reason_this_adapter_does_not_know_changes_nothing() {
    // Synthetic: a later pi's reason, a non-string, and pi's own reasons that
    // are no finished reply. None of them is evidence of a clean stop, so none
    // may end an error episode.
    for reason in [
        json!("future-stop"),
        json!(7),
        json!("pending"),
        json!("deferred"),
    ] {
        assert_eq!(
            settled(json!({"stopReason": reason, "errorClass": "content_flag"})).turn_stop(),
            None,
            "{reason}"
        );
    }
    // Synthetic: pi's other finished replies (types.d.ts StopReason).
    for reason in ["length", "toolUse"] {
        assert_eq!(
            settled(json!({"stopReason": reason})).turn_stop(),
            Some(TurnStop::Completed),
            "{reason}"
        );
    }
}

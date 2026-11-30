//! The executor's pure safety decisions as tables, and the rig its attempt
//! tests run on: an in-memory organisation writer behind an append gate, the
//! message service's own fold loop as the one `Applied` writer, and the real
//! control actor over per-pane tmux scripts. No scheduler runs here: a test is
//! the recipient slot and calls the executor itself.
//!
//! Synchronization is by returned calls, the append gate and the fold cursor.
//! Time is paused and only in-memory I/O runs under it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

/// The scheduler's production observer, tested on this file's rig.
#[path = "message_observer_tests.rs"]
mod observer;
#[path = "message_retract_tests.rs"]
mod retract;

/// The retract effect for a test that must never reach it (s3-5c).
fn no_retract() -> crate::org::message_scheduler::Retract {
    Arc::new(|_, id, _| Box::pin(async move { panic!("no retract expected for {id}") }))
}

use super::*;
use crate::{
    control::{
        reservation::{
            testing::ScriptedTmuxClient, CaptureFormat, Completion, ExpectedTag, PaneCapture,
            PaneId, PaneInspection, PaneKey, Reservation, ReservationKind, ReservationRequest,
            WaitPolicy,
        },
        service::spawn_control,
        ControlError,
    },
    eventlog::{Envelope, EventLogError},
    org::{
        agent_screen::{agent_screen, PaneBaseline},
        agent_screen_tests::{body, replay_pi, synthetic_body},
        agents::{spawn_agents_with, AgentHandle},
        message_delivery_gate::{Effect, GatedTmux},
        message_evidence::{AttemptScope, MessageEvidence},
        message_history::{
            DeliverySnapshot, HistoryUpdate, MessageHistoryHandle, RecipientObservation,
            SessionObservation,
        },
        message_scheduler::Effects,
        message_service_tests::{guarded, spawn_polled, until, utc, worker, ObservedTmux},
        messages::{recipient_observation, spawn_service_for_test, MessageClock, MessageHandle},
        OrgHandle, Request,
    },
};
use atm_core::{
    harness_control::{ControlDialog, ControlKey},
    AgentType, DialogState, Harness, InputState, LifecycleEvent, Model, SessionDomain,
    SessionStatus, TurnState,
};
use atm_org::{
    delivery::{
        next_delivery, DeliveryPolicy, DeliverySettings, DeliveryStep, FailureReason, WaitReason,
    },
    Address, AgentId, AgentStatus, DeliveryStatus, MessageContent, MessageKind, OrgCommand,
    OrgEvent, OrgState,
};
use atm_tmux::{mock::MockCall, PaneInfo, TmuxError};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch, Semaphore},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

include!("stop_message_tests.rs");

const NOT_STARTED: EffectCertainty = EffectCertainty::NotStarted;
const APPLIED: EffectCertainty = EffectCertainty::Applied;
const UNKNOWN: EffectCertainty = EffectCertainty::Unknown;

// Catch a lost exit fact or a producer that grants permission to an
// uncommitted/uncertain input. This tests the real cleanup update, no I/O.
#[test]
fn recovery_exit_update_requires_committed_sequence() {
    for (attempt, seq, want) in [
        (AttemptCommit::Absent, None, false),
        (AttemptCommit::Absent, Some(9), false),
        (AttemptCommit::Unknown, None, false),
        (AttemptCommit::Unknown, Some(9), false),
        (AttemptCommit::Committed, None, false),
        (AttemptCommit::Committed, Some(9), true),
    ] {
        for paste in [NOT_STARTED, APPLIED, UNKNOWN] {
            for enter in [NOT_STARTED, APPLIED, UNKNOWN] {
                for cancelled in [false, true] {
                    let progress = Progress {
                        attempt,
                        seq,
                        number: 1,
                        before: 8,
                        paste,
                        enter,
                        format: None,
                        settled: Some(Settled::Held),
                    };
                    let update = attempt_exit_update(MessageId::new(3), progress, cancelled);
                    assert_eq!(update.is_some(), want, "{attempt:?}/{seq:?}");
                    if let Some(update) = update {
                        let HistoryUpdate::AttemptExited {
                            id,
                            attempt_seq,
                            paste: p,
                            enter: e,
                            cancelled: c,
                        } = update
                        else {
                            panic!("cleanup produced something other than original exit facts");
                        };
                        assert_eq!(
                            (id, attempt_seq, p, e, c),
                            (MessageId::new(3), 9, paste, enter, cancelled)
                        );
                    }
                }
            }
        }
    }
}

fn assert_no_recovery(rig: &Rig, id: MessageId) {
    assert_eq!(
        rig.rt.history.recovery_candidate(id, rig.now()).unwrap(),
        None
    );
}

fn pane() -> PaneId {
    PaneId::parse("%1").unwrap()
}

async fn recovery_original(start: bool) -> (Rig, MessageId, u64) {
    // Injected policy time makes exactly one unknown look precede the bound;
    // synchronization remains the returned original work/cleanup, not a delay.
    let settings = DeliverySettings {
        guard_poll_interval: Duration::from_secs(3),
        ..DeliverySettings::default()
    };
    let mut rig = Rig::start(
        Fold::Service,
        true,
        DeliveryPolicy::new(settings).unwrap(),
        None,
    )
    .await;
    let id = if start {
        rig.ready_start_line().await
    } else {
        rig.ready_message().await
    };
    rig.script(&vec![pi(IDLE); 4]);
    rig.deliver(id).await.unwrap();
    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 0));
    let seq = rig.snapshot(id).last_attempt_seq.unwrap();
    assert!(rig
        .rt
        .history
        .recovery_candidate(id, rig.now())
        .unwrap()
        .is_some());
    (rig, id, seq)
}

async fn recovery_enter_not_sent_original() -> (Rig, MessageId, u64) {
    let settings = DeliverySettings {
        guard_poll_interval: Duration::from_secs(3),
        ..DeliverySettings::default()
    };
    let mut rig = Rig::start(
        Fold::Service,
        true,
        DeliveryPolicy::new(settings).unwrap(),
        None,
    )
    .await;
    let id = rig.ready_message().await;
    let focused = with(staged(id), |capture| capture.focused = Some(true));
    rig.script(&[pi(IDLE), pi(IDLE), focused, staged(id)]);
    rig.deliver(id).await.unwrap();
    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
    assert_eq!(rig.snapshot(id).hold, Some(ExecutorHold::EnterNotSent));
    let seq = rig.snapshot(id).last_attempt_seq.unwrap();
    assert!(rig
        .rt
        .history
        .recovery_candidate(id, rig.now())
        .unwrap()
        .is_some());
    (rig, id, seq)
}

fn recovery_registry_empty(rig: &Rig) {
    assert_eq!(rig.rt.history.recovery_registrations().unwrap(), 0);
    assert_eq!(rig.rt.evidence.recovery_registrations(), 0);
}

async fn recovery_capture_entered(
    hold: &mut CaptureHold,
    task: &mut JoinHandle<Result<(), MessageError>>,
) {
    tokio::select! {
        () = hold.entered() => {},
        result = guarded(task) => panic!("recovery returned before final capture: {result:?}"),
    }
}

// Break caught: the executor never recovers, repastes, or spends attempt 2.
#[tokio::test(start_paused = true)]
async fn recovery_renderer_release_uses_original_attempt_once() {
    for start in [false, true] {
        let (rig, id, seq) = recovery_original(start).await;
        let text = delivery_line(id, &rig.snapshot(id).message.content);
        rig.script(&[drafted(&text), drafted(&text)]);
        let mut held = rig.capture_barrier.arm(0);
        let mut task = rig.spawn_deliver(id);
        recovery_capture_entered(&mut held, &mut task).await;
        drop(held); // actual renderer/capture release event
        guarded(task).await.unwrap().unwrap();
        assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 1, 0));
        assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
        assert_eq!(
            rig.snapshot(id)
                .message
                .last_attempt
                .as_ref()
                .unwrap()
                .attempt,
            1
        );
        assert_no_recovery(&rig, id);
        recovery_registry_empty(&rig);
        rig.script(&[drafted(&text)]);
        let _ = rig.deliver(id).await;
        assert_eq!(
            (rig.pastes(), rig.keys()),
            (1, 1),
            "a second recovery sent input"
        );
        recovery_registry_empty(&rig);
    }
}

// Break caught: the final guarded capture is skipped or a refused key is retried.
#[tokio::test(start_paused = true)]
async fn recovery_changes_at_final_capture_send_no_key() {
    for case in [
        "edit",
        "wrong_id",
        "history",
        "wrapped",
        "plain",
        "unknown",
        "focus",
        "unknown_focus",
        "dialog",
        "copy",
        "running",
        "unknown_turn",
        "tag",
        "root",
        "foreground",
        "sync",
        "input_off",
        "dead",
        "paste_off",
        "empty",
    ] {
        let (rig, id, seq) = recovery_original(false).await;
        let mut changed = staged(id);
        match case {
            "edit" => changed = drafted(&format!("{} human", inbox_reference(id))),
            "wrong_id" => changed = drafted("[m999] Read: atm inbox --id m999"),
            "history" => changed = showing(&inbox_reference(id)),
            "wrapped" => {
                // Synthetic: substitute the live ID in a real wrapped capture;
                // retain its separate physical rows, never reconstruct a draft.
                changed = p3_pi(include_str!("../../../atm-pi-adapter/tests/fixtures/screen_tr4s0_default_28x40_reference_1.5.2.styled.txt"), 28);
                changed.text = changed.text.replace("m123456", &id.to_string());
            }
            "plain" => changed.format = CaptureFormat::Plain,
            "unknown" => changed = pi("unrecognized editor\n"),
            "focus" => changed.focused = Some(true),
            "unknown_focus" => changed.focused = None,
            "dialog" => changed = pi(POPUP),
            "copy" => changed.inspection.in_mode = true,
            "running" => changed = pi(include_str!("../../../atm-pi-adapter/tests/fixtures/screen_styled_p1_R-state-001-120x40_1.5.0.txt")),
            "unknown_turn" => changed = pi("unknown turn\n"),
            "tag" => changed.inspection.local_agent_tag = Some("demo/other".into()),
            "root" => changed.inspection.pane.pane_pid = 999,
            "foreground" => changed.inspection.foreground_command = Some("sh".into()),
            "sync" => changed.inspection.synchronized = true,
            "input_off" => changed.inspection.input_off = true,
            "dead" => changed.inspection.dead = true,
            "paste_off" => changed.inspection.bracketed_paste = Some(false),
            "empty" => changed = pi(IDLE),
            _ => unreachable!(),
        }
        rig.script(&[staged(id), changed]);
        let _ = rig.deliver(id).await;
        // A wrong capture format can fail the transport before consuming all
        // scripted logical reads; only input/claim outcomes are the contract.
        assert_eq!((rig.pastes(), rig.keys()), (1, 0), "{case}");
        assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
        assert_no_recovery(&rig, id);
        recovery_registry_empty(&rig);
        rig.script(&[staged(id)]);
        let _ = rig.deliver(id).await;
        assert_eq!(
            (rig.pastes(), rig.keys()),
            (1, 0),
            "{case}: a second recovery sent input"
        );
        recovery_registry_empty(&rig);
    }
}

// Break caught: receipt/rebind/cancel after queueing the final capture still sends Enter.
#[tokio::test(start_paused = true)]
async fn recovery_veto_after_final_capture_entry_sends_no_key() {
    for veto in ["receipt", "rebind", "away_back", "cancel"] {
        let (rig, id, seq) = recovery_original(false).await;
        rig.script(&[staged(id), staged(id)]);
        let mut held = rig.capture_barrier.arm(1);
        let mut task = rig.spawn_deliver(id);
        recovery_capture_entered(&mut held, &mut task).await;
        match veto {
            "receipt" => rig.prompt("s1", inbox_reference(id)),
            "cancel" => {
                // Use the real daemon shutdown source, not a test-side revoke.
                // Injected services stay independently alive, so aborting work
                // cannot mask a missing veto while the final capture is held.
                let dir = tempfile::tempdir().unwrap();
                let mut services =
                    crate::server::methods::MethodServices::new(rig.rt.registry.clone());
                services.org = rig.org.clone();
                services.control = Some(rig.rt.control.clone());
                services.agents = Some(rig.rt.agents.clone());
                services.messages = rig.messages.clone();
                services.message_tap = Some((rig.rt.evidence.clone(), rig.rt.history.clone()));
                let shutdown = CancellationToken::new();
                shutdown.cancel(); // parent signal, distinct from messages' token
                let server = crate::server::DaemonServer::with_services(
                    dir.path().join("atm.sock"),
                    services,
                    shutdown,
                );
                guarded(server.run()).await.unwrap();
                assert!(!rig.rt.cancel.is_cancelled());
            }
            "rebind" | "away_back" => {
                let next = rig
                    .commit(OrgCommand::Adopt {
                        agent_id: worker(),
                        pane: "%1".into(),
                        session_id: Some("s2".into()),
                    })
                    .await;
                rig.folded(next).await;
                if veto == "away_back" {
                    let restored = rig
                        .commit(OrgCommand::Adopt {
                            agent_id: worker(),
                            pane: "%1".into(),
                            session_id: Some("s1".into()),
                        })
                        .await;
                    rig.folded(restored).await;
                }
            }
            _ => unreachable!(),
        }
        drop(held);
        let _ = guarded(task).await.unwrap();
        assert_eq!((rig.pastes(), rig.keys()), (1, 0), "{veto}");
        if veto == "receipt" {
            assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
        } else {
            assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
        }
        recovery_registry_empty(&rig);
    }
}

async fn acknowledge(rig: &Rig, id: MessageId) {
    use crate::org::{message_service_tests::pane as caller, messages::AckParams};
    let ack = rig
        .messages
        .as_ref()
        .unwrap()
        .ack(AckParams { ids: vec![id] }, caller("%1"))
        .await;
    assert_eq!(ack.unwrap().count, 1);
}

// A reservation and a stale PasteNow do not grant input after the writer's veto.
#[tokio::test(start_paused = true)]
async fn ack_pre_attempt_capture_sends_no_input() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE)]);
    let mut held = rig.capture_barrier.arm(0);
    let mut task = rig.spawn_deliver(id);
    recovery_capture_entered(&mut held, &mut task).await;
    acknowledge(&rig, id).await;
    drop(held);
    let _ = guarded(task).await.unwrap();
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Failed);
    assert!(snapshot.last_attempt_seq.is_none());
    assert_eq!((rig.pastes(), rig.keys()), (0, 0));
    assert!(rig.rt.evidence.snapshot(id).is_err());
}

// Losing an already pasted draft would drop the original attempt's accounting.
#[tokio::test(start_paused = true)]
async fn ack_during_paste_return_preserves_original_accounting() {
    for submit in [true, false] {
        let settings = DeliverySettings {
            guard_poll_interval: Duration::from_secs(3),
            ..DeliverySettings::default()
        };
        let mut rig = Rig::start(
            Fold::Service,
            true,
            DeliveryPolicy::new(settings).unwrap(),
            None,
        )
        .await;
        let id = rig.ready_message().await;
        let staged = staged(id);
        let look = if submit {
            staged.clone()
        } else {
            with(staged.clone(), |capture| capture.focused = Some(true))
        };
        rig.script(&[pi(IDLE), pi(IDLE), look, staged]);
        rig.tmux_gate.hold_next(Effect::PasteText).unwrap();
        let task = rig.spawn_deliver(id);
        guarded(rig.tmux_gate.entered()).await;
        let seq = rig.snapshot(id).last_attempt_seq.unwrap();
        acknowledge(&rig, id).await;
        assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Failed);
        rig.tmux_gate.release();
        if submit {
            rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
            guarded(rig.tmux_gate.entered()).await;
            rig.prompt("s1", inbox_reference(id));
            rig.tmux_gate.release();
        }
        guarded(task).await.unwrap().unwrap();
        let snapshot = rig.snapshot(id);
        assert!(snapshot.message.read_at.is_some());
        assert_eq!((rig.pastes(), rig.keys()), (1, usize::from(submit)));
        assert_eq!(snapshot.message.last_attempt.as_ref().unwrap().attempt, 1);
        if submit {
            assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
            assert_eq!(
                snapshot.message.receipt.unwrap().confirmation,
                "prompt_submit_exact_reference"
            );
        } else {
            assert_eq!(snapshot.last_attempt_seq, Some(seq));
            assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
            assert_eq!(snapshot.message.failure.as_deref(), Some("recipient acknowledged; automatic delivery cancelled; a prior attempt may still finish or have left a draft"));
            assert_no_recovery(&rig, id);
        }
    }
}

// Never replace a real receipt or repeat a key already consumed by tmux.
#[tokio::test(start_paused = true)]
async fn ack_during_enter_return_keeps_late_receipt() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let task = rig.spawn_deliver(id);
    guarded(rig.tmux_gate.entered()).await;
    acknowledge(&rig, id).await;
    let cancelled = rig.snapshot(id).message;
    assert_eq!(cancelled.status, DeliveryStatus::Failed);
    assert!(cancelled.receipt.is_none());
    rig.prompt("s1", inbox_reference(id));
    rig.tmux_gate.release();
    guarded(task).await.unwrap().unwrap();
    let delivered = rig.snapshot(id).message;
    assert_eq!(delivered.status, DeliveryStatus::Delivered);
    assert_eq!(delivered.last_attempt, cancelled.last_attempt);
    assert_eq!(delivered.read_at, cancelled.read_at);
    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    assert!(rig.rt.evidence.snapshot(id).is_err());
}

// Terminal fold invalidates even a claim queued at its final capture.
#[tokio::test(start_paused = true)]
async fn ack_revokes_pending_and_claimed_recovery() {
    for claimed in [false, true] {
        let (rig, id, seq) = recovery_enter_not_sent_original().await;
        if claimed {
            rig.script(&[staged(id), staged(id)]);
            let mut held = rig.capture_barrier.arm(1);
            let mut task = rig.spawn_deliver(id);
            recovery_capture_entered(&mut held, &mut task).await;
            acknowledge(&rig, id).await;
            drop(held);
            let _ = guarded(task).await.unwrap();
        } else {
            acknowledge(&rig, id).await;
            let _ = rig.deliver(id).await;
        }
        let snapshot = rig.snapshot(id);
        assert_eq!(snapshot.message.status, DeliveryStatus::Failed);
        assert_eq!(snapshot.last_attempt_seq, Some(seq));
        assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
        assert_eq!((rig.pastes(), rig.keys()), (1, 0));
        assert_no_recovery(&rig, id);
        recovery_registry_empty(&rig);
    }
}

// Break caught: a no-Enter refusal changes the hold and its lifetime notice key.
#[tokio::test(start_paused = true)]
async fn recovery_refusal_preserves_original_enter_not_sent() {
    for final_capture in [false, true] {
        let (rig, id, seq) = recovery_enter_not_sent_original().await;
        let focused = with(staged(id), |capture| capture.focused = Some(true));
        if final_capture {
            rig.script(&[staged(id), focused]);
        } else {
            rig.script(&[focused]);
        }
        assert!(rig.deliver(id).await.is_err());
        let snapshot = rig.snapshot(id);
        assert_eq!(
            snapshot.hold,
            Some(ExecutorHold::EnterNotSent),
            "final={final_capture}"
        );
        assert_eq!(snapshot.last_attempt_seq, Some(seq));
        assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
        assert_eq!((rig.pastes(), rig.keys()), (1, 0));
        assert_no_recovery(&rig, id);
        recovery_registry_empty(&rig);
    }
}

// Break caught: cancellation wins after tmux took a key, but leaves no audit.
#[tokio::test(start_paused = true)]
async fn recovery_cancelled_enter_is_audited_and_stays_unknown() {
    let (mut rig, id, seq) = recovery_enter_not_sent_original().await;
    rig.script(&[staged(id), staged(id)]);
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let task = rig.spawn_deliver(id);
    guarded(rig.tmux_gate.entered()).await;
    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    // Effect already happened; its reply is held. The biased cancel arm must
    // audit uncertainty, not infer that tmux did nothing from a lost reply.
    rig.rt.cancel.cancel();
    rig.tmux_gate.release();
    assert!(guarded(task).await.unwrap().is_err());
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
    assert_eq!(
        rig.snapshot(id).hold,
        Some(ExecutorHold::InputOutcomeUnknown)
    );
    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    assert_no_recovery(&rig, id);
    recovery_registry_empty(&rig);
    guarded(rig.rt.control.flush_audits()).await;
    guarded(rig.org.snapshot()).await.unwrap();
    let mut audits = Vec::new();
    while let Ok(event) = rig.committed.try_recv() {
        if event.kind == "control.sent" {
            audits.push(event);
        }
    }
    assert_eq!(audits.len(), 1, "the uncertain Enter needs one audit");
    let audit = audits.first().unwrap();
    assert_eq!(audit.body["action"]["message"], id.to_string());
    assert_eq!(audit.body["action"]["op"], "enter");
    assert_eq!(audit.body["action"]["outcome"], "error");
}

#[tokio::test(start_paused = true)]
async fn recovery_unknown_enter_never_repeats() {
    let (rig, id, seq) = recovery_original(false).await;
    rig.script(&[staged(id), staged(id)]);
    rig.tmux_gate
        .fail_next_after_effect(Effect::SendKeys)
        .unwrap();
    assert!(rig.deliver(id).await.is_err());
    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 1, 0));
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
    assert_no_recovery(&rig, id);
    recovery_registry_empty(&rig);
}

// Break caught: recovery acknowledges a receipt before Delivered can fold.
#[tokio::test(start_paused = true)]
async fn recovery_receipt_commit_failure_keeps_receipt() {
    let (mut rig, id, seq) = recovery_original(false).await;
    rig.script(&[staged(id), staged(id)]);
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let task = rig.spawn_deliver(id);
    guarded(rig.tmux_gate.entered()).await;
    rig.prompt("s1", inbox_reference(id));
    rig.hold(); // in-memory append-entry gate, never a filesystem wait
    rig.tmux_gate.release();
    guarded(task).await.unwrap().unwrap();
    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);
    let receipt = rig
        .rt
        .evidence
        .receipt(id)
        .unwrap()
        .expect("uncommitted receipt stays retained");
    recovery_registry_empty(&rig);
    rig.release();
    // Accepted writes still run after their callers timed out; a FIFO fence
    // proves the late Delivered fold without another key or confirmation window.
    guarded(rig.org.snapshot()).await.unwrap();
    rig.folded(rig.org.status().unwrap()).await;
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert_eq!(rig.rt.evidence.receipt(id).unwrap(), Some(receipt.clone()));
    rig.rt.evidence.acknowledge(id, &receipt).unwrap();
    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    recovery_registry_empty(&rig);
}

#[tokio::test(start_paused = true)]
async fn recovery_stalled_capture_consumes_once_and_holds() {
    let (rig, id, seq) = recovery_original(false).await;
    rig.script(&[staged(id)]);
    let mut held = rig.capture_barrier.arm(0);
    let mut task = rig.spawn_deliver(id);
    recovery_capture_entered(&mut held, &mut task).await;
    tokio::time::advance(ATTEMPT_WORK_BUDGET).await;
    drop(held);
    let _ = guarded(task).await.unwrap();
    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
    assert!(rig.snapshot(id).hold.is_some());
    assert_no_recovery(&rig, id);
    recovery_registry_empty(&rig);
}

// ---------------------------------------------------------------------------
// Error to certainty
// ---------------------------------------------------------------------------

/// One table row per variant. No `_` arm: a new variant needs an arm here,
/// and `VARIANTS` and the table then need its row.
fn variant(error: &ReservationError) -> usize {
    match error {
        ReservationError::NotImplemented { .. } => 0,
        ReservationError::InvalidRequest { .. } => 1,
        ReservationError::Busy { .. } => 2,
        ReservationError::StaleReservation => 3,
        ReservationError::ScreenChanged { .. } => 4,
        ReservationError::TagMismatch { .. } => 5,
        ReservationError::PaneGone { .. } => 6,
        ReservationError::InvalidObservation { .. } => 7,
        ReservationError::Quarantined { .. } => 8,
        ReservationError::Unavailable => 9,
        ReservationError::Timeout => 10,
        ReservationError::Control(_) => 11,
        ReservationError::PacingRefused { .. } => 12,
        ReservationError::PaneInputRefused { .. } => 13,
        ReservationError::UnsafePaste { .. } => 14,
    }
}
const VARIANTS: usize = 15;

fn control_errors() -> Vec<ControlError> {
    let pane = || "%1".to_string();
    vec![
        // Documented as before effect, and still Unknown here: the executor
        // never tells one `Control` from another. Reserved input reports a
        // pane that refuses input as `PaneInputRefused` instead.
        ControlError::SendRefused {
            pane: pane(),
            reason: "pane is in a mode",
        },
        ControlError::Tmux {
            context: "paste".into(),
            source: TmuxError::ParseError("lost".into()),
        },
        ControlError::NoSession { target: pane() },
        ControlError::NoPane {
            session: "s1".into(),
        },
        ControlError::AmbiguousTarget {
            target: pane(),
            count: 2,
            ids: "s1, s2".into(),
        },
        ControlError::AgentClearing {
            pane: pane(),
            agent: worker(),
        },
        ControlError::PaneQuarantined {
            pane: pane(),
            agent: worker(),
        },
        ControlError::OrganisationUnavailable { pane: pane() },
    ]
}

#[test]
fn reservation_error_certainty_table() {
    let mut table = vec![
        // "Before effect" for one guarded paste/key call in U8c's table.
        (
            ReservationError::NotImplemented { operation: "paste" },
            NOT_STARTED,
        ),
        (
            ReservationError::InvalidRequest {
                reason: "kind".into(),
            },
            NOT_STARTED,
        ),
        (
            ReservationError::Busy {
                agent: worker(),
                pane: Some(pane()),
            },
            NOT_STARTED,
        ),
        (ReservationError::StaleReservation, NOT_STARTED),
        (
            ReservationError::ScreenChanged { pane: pane() },
            NOT_STARTED,
        ),
        (
            ReservationError::PacingRefused { pane: pane() },
            NOT_STARTED,
        ),
        // A pane in a mode, dead, synchronized or with its input off.
        (
            ReservationError::PaneInputRefused {
                pane: pane(),
                reason: "pane is in a mode",
            },
            NOT_STARTED,
        ),
        (ReservationError::UnsafePaste { pane: pane() }, NOT_STARTED),
        (
            ReservationError::TagMismatch {
                pane: pane(),
                expected: ExpectedTag::Agent(worker()),
                actual: None,
            },
            NOT_STARTED,
        ),
        (ReservationError::PaneGone { pane: pane() }, NOT_STARTED),
        (
            ReservationError::InvalidObservation {
                pane: pane(),
                reason: "frame".into(),
            },
            NOT_STARTED,
        ),
        (
            ReservationError::Quarantined {
                agent: worker(),
                pane: None,
            },
            NOT_STARTED,
        ),
        // "May follow an effect".
        (ReservationError::Unavailable, UNKNOWN),
        (ReservationError::Timeout, UNKNOWN),
    ];
    table.extend(
        control_errors()
            .into_iter()
            .map(|error| (ReservationError::Control(error), UNKNOWN)),
    );

    let mut covered = [false; VARIANTS];
    for (error, expected) in &table {
        assert_eq!(certainty(error), *expected, "{error:?}");
        // Whatever the variant, an error never proves that input was typed.
        assert_ne!(certainty(error), APPLIED, "{error:?}");
        covered[variant(error)] = true;
    }
    assert_eq!(covered, [true; VARIANTS], "a variant has no table row");
    // The paste call's own result: only Ok says the text was typed.
    assert_eq!(paste_certainty(&Ok(())), APPLIED);
    let refused = Err(ReservationError::ScreenChanged { pane: pane() });
    assert_eq!(paste_certainty(&refused), NOT_STARTED);
    assert_eq!(paste_certainty(&Err(ReservationError::Timeout)), UNKNOWN);
}

// ---------------------------------------------------------------------------
// The guard decision over plain facts
// ---------------------------------------------------------------------------

fn screen(input: InputState, turn: TurnState, dialog: DialogState) -> ScreenFacts {
    let mut facts = ScreenFacts::default();
    facts.input = input;
    facts.turn = turn;
    facts.dialog = dialog;
    facts
}

/// Facts that allow `input`: the base every row changes one fact of.
fn allowing(input: GuardedInput) -> DeliveryGuardFacts {
    let (editor, staged) = match input {
        GuardedInput::Paste | GuardedInput::InboxPaste => (InputState::Empty, Some(false)),
        GuardedInput::Enter => (InputState::Draft, Some(true)),
    };
    DeliveryGuardFacts {
        input,
        screen: screen(editor, TurnState::NotRunning, DialogState::None),
        control_dialog: ControlDialog::None,
        staged,
        focused: Some(false),
        bracketed_paste: Some(true),
        in_mode: false,
        dead: false,
        synchronized: false,
        input_off: false,
    }
}

fn dialogs() -> Vec<DialogState> {
    vec![
        DialogState::Unknown,
        DialogState::FolderTrust {
            folder: "/demo".into(),
        },
        DialogState::Permission,
        DialogState::Other,
    ]
}

/// What the control read can show in place of "no dialog": unread, a popup
/// it cannot name, and dialogs whose own Enter would accept something.
fn control_dialogs() -> Vec<ControlDialog> {
    let key = ControlKey::Enter;
    vec![
        ControlDialog::Unknown,
        ControlDialog::Blocked,
        ControlDialog::LaunchSkip { key },
        ControlDialog::CurrentWorktree {
            selected: true,
            accept: key,
        },
        ControlDialog::FolderTrust {
            folder: "/demo".into(),
            selected_accept: true,
            select_accept: None,
            accept: key,
        },
    ]
}

#[test]
fn custom_status_delivery_guard_reads_actual_capture() {
    use crate::org::agent_screen_tests::{
        capture, pinned, CLAUDE_STATUS_116_DRAFT, CLAUDE_STATUS_116_FRESH, ROOT,
    };
    let reader = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = pinned("claude");
    let reference = "[m42] Read: atm inbox --id m42";
    let mut frame = capture(
        CLAUDE_STATUS_116_FRESH,
        CaptureFormat::Ansi,
        Some(ROOT),
        Some("claude"),
    );
    frame.focused = Some(false);
    let paste = guard_facts(GuardedInput::Paste, &frame, reader, &baseline, reference);
    assert_eq!(paste.screen.input, InputState::Empty);
    assert!(guard_allows_input(&paste));
    assert!(!guard_allows_input(&guard_facts(
        GuardedInput::Enter,
        &frame,
        reader,
        &baseline,
        reference
    )));
    assert!(!guard_allows_input(&guard_facts(
        GuardedInput::Paste,
        &frame,
        reader,
        &PaneBaseline::unproven(),
        reference
    )));
    frame.focused = Some(true);
    assert!(!guard_allows_input(&guard_facts(
        GuardedInput::Paste,
        &frame,
        reader,
        &baseline,
        reference
    )));
    frame.focused = Some(false);

    // Synthetic: stage the reference in the actual empty frame without altering history.
    frame.text = frame
        .text
        .replace("❯\u{a0}", &format!("❯\u{a0}{reference}"));
    assert!(guard_allows_input(&guard_facts(
        GuardedInput::Enter,
        &frame,
        reader,
        &baseline,
        reference
    )));
    assert!(!guard_allows_input(&guard_facts(
        GuardedInput::Paste,
        &frame,
        reader,
        &baseline,
        reference
    )));
    assert!(!guard_allows_input(&guard_facts(
        GuardedInput::Enter,
        &frame,
        reader,
        &baseline,
        "wrong reference"
    )));

    // The real draft's late disclaimer still leaves turn Unknown: matching is not permission.
    frame.text = body(CLAUDE_STATUS_116_DRAFT).into();
    let enter = guard_facts(GuardedInput::Enter, &frame, reader, &baseline, reference);
    assert_eq!(enter.staged, Some(true));
    assert_eq!(enter.screen.turn, TurnState::Unknown);
    assert!(!guard_allows_input(&enter));
}

#[test]
fn delivery_guard_plain_facts_table() {
    type Change = Box<dyn Fn(&mut DeliveryGuardFacts)>;
    for input in [GuardedInput::Paste, GuardedInput::Enter] {
        let base = allowing(input);
        assert!(guard_allows_input(&base), "{base:?}");

        // Each row changes one fact of the allowing base.
        let mut refusing: Vec<(&str, Change)> = vec![
            ("owner is focused", Box::new(|f| f.focused = Some(true))),
            ("focus is unknown", Box::new(|f| f.focused = None)),
            (
                "bracketed paste is off",
                Box::new(|f| f.bracketed_paste = Some(false)),
            ),
            ("pane is in a mode", Box::new(|f| f.in_mode = true)),
            ("pane is dead", Box::new(|f| f.dead = true)),
            (
                "the window's panes are synchronized",
                Box::new(|f| f.synchronized = true),
            ),
            ("the pane's input is off", Box::new(|f| f.input_off = true)),
            (
                "turn is running",
                Box::new(|f| f.screen.turn = TurnState::Running),
            ),
            (
                "turn is unknown",
                Box::new(|f| f.screen.turn = TurnState::Unknown),
            ),
            (
                "nothing is known",
                Box::new(|f| f.screen = ScreenFacts::default()),
            ),
        ];
        for dialog in dialogs() {
            refusing.push((
                "a dialog, or none proven",
                Box::new(move |f| f.screen.dialog = dialog.clone()),
            ));
        }
        // The control read's dialog refuses on its own, for either input,
        // with every other fact allowing.
        for dialog in control_dialogs() {
            refusing.push((
                "the control read shows a dialog, or none proven",
                Box::new(move |f| f.control_dialog = dialog.clone()),
            ));
        }
        for (why, change) in &refusing {
            let mut facts = base.clone();
            change(&mut facts);
            assert!(!guard_allows_input(&facts), "{why}: {facts:?}");
        }

        // Facts that leave the decision alone.
        let allowed: Vec<(&str, Change)> = vec![
            (
                "an unreported bracketed-paste flag (tmux before 3.7)",
                Box::new(|f| f.bracketed_paste = None),
            ),
            (
                "fresh-editor evidence is not a delivery fact",
                Box::new(|f| f.screen.fresh_editor = atm_core::FreshEditorEvidence::Present),
            ),
        ];
        for (why, change) in &allowed {
            let mut facts = base.clone();
            change(&mut facts);
            assert!(guard_allows_input(&facts), "{why}: {facts:?}");
        }
    }

    // Paste reads the editor, never the match: only a positively empty editor.
    for editor in [InputState::Unknown, InputState::Draft] {
        let mut facts = allowing(GuardedInput::Paste);
        facts.screen.input = editor;
        assert!(!guard_allows_input(&facts), "{facts:?}");
        // A match cannot stand in for the empty editor.
        facts.staged = Some(true);
        assert!(!guard_allows_input(&facts), "{facts:?}");
    }
    for staged in [Some(true), Some(false), None] {
        let mut facts = allowing(GuardedInput::Paste);
        facts.staged = staged;
        assert!(guard_allows_input(&facts), "{facts:?}");
    }

    // Enter reads the adapter's exact match, never the editor state alone.
    for staged in [Some(false), None] {
        for editor in [InputState::Draft, InputState::Empty, InputState::Unknown] {
            let mut facts = allowing(GuardedInput::Enter);
            facts.staged = staged;
            facts.screen.input = editor;
            assert!(!guard_allows_input(&facts), "{facts:?}");
        }
    }
    // Nor the match alone: a draft that matches in an editor read as empty
    // or unknown is a screen nobody understood, and gets no Enter.
    for editor in [InputState::Empty, InputState::Unknown] {
        let mut facts = allowing(GuardedInput::Enter);
        facts.screen.input = editor;
        assert_eq!(facts.staged, Some(true));
        assert!(!guard_allows_input(&facts), "{facts:?}");
    }

    // An exact match overrides no dialog, whatever else the screen shows
    // (the command-completion frames: a match under a popup).
    for dialog in dialogs() {
        for turn in [TurnState::NotRunning, TurnState::Unknown] {
            let mut facts = allowing(GuardedInput::Enter);
            facts.screen = screen(InputState::Draft, turn, dialog.clone());
            assert!(!guard_allows_input(&facts), "{facts:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// Exit facts to disposition
// ---------------------------------------------------------------------------

const COMMITS: [AttemptCommit; 3] = [
    AttemptCommit::Absent,
    AttemptCommit::Unknown,
    AttemptCommit::Committed,
];
const CERTAINTIES: [EffectCertainty; 3] = [NOT_STARTED, APPLIED, UNKNOWN];
const TOKENS: [Option<bool>; 3] = [Some(true), Some(false), None];

fn exit(
    attempt: AttemptCommit,
    receipt: bool,
    paste: EffectCertainty,
    token_visible: Option<bool>,
) -> AttemptExitFacts {
    AttemptExitFacts {
        attempt,
        receipt,
        paste,
        token_visible,
        enter: NOT_STARTED,
    }
}

/// The same facts with an Enter call that returned Ok, or whose outcome is
/// unknown.
fn entered(enter: EffectCertainty, facts: AttemptExitFacts) -> AttemptExitFacts {
    AttemptExitFacts { enter, ..facts }
}

#[test]
fn attempt_exit_disposition_table() {
    use AttemptCommit::{Absent, Committed, Unknown as Lost};
    use AttemptDisposition::{Deliver, Fail, Hold, NoAttempt, Unaccountable};
    let visible = Hold(ExecutorHold::TokenVisible);
    let unknown = Hold(ExecutorHold::InputOutcomeUnknown);
    let staged = Hold(ExecutorHold::EnterNotSent);

    // The rows of the error disposition checklist, by what is known at exit.
    let rows = [
        // Before any attempt: a failed precheck, a moved pane, cancellation
        // before the commit, or an execute that returned no new envelope.
        (exit(Absent, false, NOT_STARTED, None), NoAttempt),
        // The attempt's reply was lost and the fence did not account for it.
        (exit(Lost, false, NOT_STARTED, None), Unaccountable),
        // Committed, and the paste was never dispatched or sent nothing: an
        // arm that failed, a refused guard, a deadline or cancellation
        // before the effect.
        (exit(Committed, false, NOT_STARTED, None), Fail),
        (exit(Committed, false, NOT_STARTED, Some(false)), Fail),
        // A token on the screen is not ours when we typed nothing.
        (exit(Committed, false, NOT_STARTED, Some(true)), Fail),
        // Applied paste and no Enter: the staging bound, a refused Enter on
        // an exact draft, a recipient that changed, cancellation after the
        // paste. With the token on screen the hold says so: the reference
        // is staged and nothing submitted it.
        (exit(Committed, false, APPLIED, Some(true)), staged),
        (exit(Committed, false, APPLIED, Some(false)), unknown),
        (exit(Committed, false, APPLIED, None), unknown),
        // The paste's own outcome is unknown: a timeout, a lost reply, work
        // aborted while it was dispatched.
        (exit(Committed, false, UNKNOWN, Some(true)), staged),
        (exit(Committed, false, UNKNOWN, Some(false)), unknown),
        (exit(Committed, false, UNKNOWN, None), unknown),
        // An Enter that returned Ok and no receipt at the confirmation
        // deadline (also one already past): unconfirmed, with the token.
        (
            entered(APPLIED, exit(Committed, false, APPLIED, Some(true))),
            visible,
        ),
        (
            entered(APPLIED, exit(Committed, false, APPLIED, None)),
            unknown,
        ),
        // An Enter whose outcome is unknown: the token says nothing more.
        (
            entered(UNKNOWN, exit(Committed, false, APPLIED, Some(true))),
            unknown,
        ),
        (
            entered(UNKNOWN, exit(Committed, false, APPLIED, None)),
            unknown,
        ),
        // An exact receipt wins: over a failure, over a hold, before the
        // paste, and for an older attempt's scope with no attempt of this run.
        (exit(Committed, true, NOT_STARTED, None), Deliver),
        (exit(Committed, true, APPLIED, Some(true)), Deliver),
        (exit(Committed, true, UNKNOWN, None), Deliver),
        (exit(Absent, true, NOT_STARTED, None), Deliver),
        (exit(Lost, true, NOT_STARTED, None), Deliver),
    ];
    for (facts, expected) in rows {
        assert_eq!(disposition(&facts), expected, "{facts:?}");
    }

    // The rules behind the rows, over every combination of facts.
    let all = COMMITS.into_iter().flat_map(|attempt| {
        CERTAINTIES.into_iter().flat_map(move |paste| {
            (CERTAINTIES.into_iter()).map(move |enter| (attempt, paste, enter))
        })
    });
    for (attempt, paste, enter) in all {
        {
            for token in TOKENS {
                let delivered = entered(enter, exit(attempt, true, paste, token));
                assert_eq!(disposition(&delivered), Deliver);
                let facts = entered(enter, exit(attempt, false, paste, token));
                let decided = disposition(&facts);
                assert_ne!(decided, Deliver, "{facts:?}");
                // Only a paste known to have sent nothing may be failed, and
                // only for a committed attempt.
                assert_eq!(
                    decided == Fail,
                    attempt == Committed && paste == NOT_STARTED,
                    "{facts:?}"
                );
                // "Nothing to settle" needs both: no attempt and no input.
                assert_eq!(
                    decided == NoAttempt,
                    attempt == Absent && paste == NOT_STARTED,
                    "{facts:?}"
                );
                if paste != NOT_STARTED {
                    // Something may have been typed: a hold, or an error
                    // when there is no attempt to hold it under.
                    // The reason: an unknown Enter first, then the token
                    // with what is known of the Enter.
                    let hold = match (enter, token) {
                        (UNKNOWN, _) => unknown,
                        (NOT_STARTED, Some(true)) => staged,
                        (APPLIED, Some(true)) => visible,
                        _ => unknown,
                    };
                    let expected = if attempt == Committed {
                        hold
                    } else {
                        Unaccountable
                    };
                    assert_eq!(decided, expected, "{facts:?}");
                }
                // The executor never reports that the draft's text differs.
                assert_ne!(decided, Hold(ExecutorHold::StagedMismatch), "{facts:?}");
            }
        }
    }
}

#[test]
fn attempt_exit_cleanup_table() {
    use AttemptDisposition::{Deliver, Fail, Hold, NoAttempt, Unaccountable};
    use Settled::{Held, LeftToPolicy, Neither, Written};
    let holds = [
        ExecutorHold::TokenVisible,
        ExecutorHold::InputOutcomeUnknown,
        ExecutorHold::StagedMismatch,
    ];
    let mut rows = vec![
        // Nothing is owed.
        (NoAttempt, Written, true),
        (NoAttempt, Held, true),
        (NoAttempt, Neither, true),
        (NoAttempt, LeftToPolicy, true),
        // The receipt stays retained until Delivered is folded: a stalled
        // organisation write is not a cleanup failure.
        (Deliver, Written, true),
        (Deliver, Held, true),
        (Deliver, Neither, true),
        (Deliver, LeftToPolicy, true),
        // A zero-effect failure: written, or held in its place when the
        // organisation stalled. With neither, nothing vetoes a retry.
        (Fail, Written, true),
        (Fail, Held, true),
        (Fail, Neither, false),
        // A final attempt recorded as having typed nothing: no retry can
        // follow it, so nothing is left to veto.
        (Fail, LeftToPolicy, true),
        // No sequence to retain anything under.
        (Unaccountable, Written, false),
        (Unaccountable, Held, false),
        (Unaccountable, Neither, false),
        (Unaccountable, LeftToPolicy, false),
    ];
    for hold in holds {
        // A retained hold is a successful cleanup, whatever could not be
        // persisted; an unretained one is the quarantine case. Nothing is
        // ever written for a hold, so "written" retains nothing.
        rows.push((Hold(hold), Held, true));
        rows.push((Hold(hold), Neither, false));
        rows.push((Hold(hold), Written, false));
        rows.push((Hold(hold), LeftToPolicy, false));
    }
    for (decided, settled, expected) in rows {
        assert_eq!(
            cleanup_succeeds(decided, settled),
            expected,
            "{decided:?} {settled:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The reference
// ---------------------------------------------------------------------------

#[test]
fn inbox_reference_is_one_printable_ascii_line_for_any_id() {
    for seq in [1, 123, 123_456, u64::MAX] {
        let id = MessageId::new(seq);
        let reference = inbox_reference(id);
        assert_eq!(reference, format!("[m{seq}] Read: atm inbox --id m{seq}"));
        assert!(
            reference.bytes().all(|b| (b' '..=b'~').contains(&b)),
            "{reference:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The token on the screen, and the session an attempt is confirmed against
// ---------------------------------------------------------------------------

fn shot(format: CaptureFormat, text: &str) -> PaneCapture {
    let mut capture = frame("demo/worker");
    capture.format = format;
    capture.text = text.into();
    capture
}

#[test]
fn token_split_by_style_or_wrap_still_visible() {
    let id = MessageId::new(123);
    let visible = |format, text: &str| token_visible(&shot(format, text), id);
    for format in [CaptureFormat::Ansi, CaptureFormat::Plain] {
        // One row, as the editor or the transcript shows the reference.
        assert_eq!(
            visible(format, "> [m123] Read: atm inbox --id m123   \n"),
            Some(true)
        );
        // A row break inside the token (a pane narrower than the token).
        assert_eq!(visible(format, "> [m1\n23] Read: atm\n"), Some(true));
        // Another message's token, and a longer id that starts the same.
        assert_eq!(visible(format, "> [m124] Read: atm\n"), Some(false));
        assert_eq!(visible(format, "> [m1234] Read: atm\n"), Some(false));
        // The id without its brackets (the command's own argument) is no token.
        assert_eq!(visible(format, "atm inbox --id m123\n"), Some(false));
        assert_eq!(visible(format, "\n\n"), Some(false));
    }
    // A style change inside the token: the raw bytes do not hold it, the
    // decoded cells do.
    let styled = "\x1b[1m> [m1\x1b[0m23] Read\x1b[7m \x1b[0m\n";
    assert!(!styled.contains("[m123]"));
    assert_eq!(visible(CaptureFormat::Ansi, styled), Some(true));
    // A style change and a row break together.
    assert_eq!(
        visible(CaptureFormat::Ansi, "\x1b[1m[m\x1b[0m1\n23]\n"),
        Some(true)
    );
    // A styled capture the decoder refuses is unknown, never "absent".
    assert_eq!(visible(CaptureFormat::Ansi, "\x1b[2J[m123] Read\n"), None);
}

#[test]
fn attempt_session_table() {
    use AgentStatus::{Clearing, Down, Ready, Starting, Stuck};
    let (s1, s2) = (SessionId::new("s1"), SessionId::new("s2"));
    let session = |status, recorded, eligible| attempt_session(status, recorded, eligible);
    // Ready and bound to the pane's one eligible row: confirm against it.
    assert_eq!(
        session(Ready, Some(&s1), Some(&s1)).unwrap(),
        Some(s1.clone())
    );
    // Ready, nothing bound and no eligible row: a lazy first prompt.
    assert_eq!(session(Ready, None, None).unwrap(), None);
    let refused = [
        // The binding's row is gone, or another session holds the pane.
        (Ready, Some(&s1), None),
        (Ready, Some(&s1), Some(&s2)),
        // A row the agent is not bound to is nothing to confirm against.
        (Ready, None, Some(&s1)),
    ];
    for (status, recorded, eligible) in refused {
        assert!(
            matches!(
                session(status, recorded, eligible),
                Err(MessageError::Refused(_))
            ),
            "{status:?} {recorded:?} {eligible:?}"
        );
    }
    // No other status takes a delivery, whatever is bound.
    for status in [Starting, Clearing, Stuck, Down] {
        for (recorded, eligible) in [(Some(&s1), Some(&s1)), (None, None)] {
            assert!(
                matches!(
                    session(status, recorded, eligible),
                    Err(MessageError::Refused(_))
                ),
                "{status:?} {recorded:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// The rig
// ---------------------------------------------------------------------------

/// One actual compound-capture return, held by an event, not a timer/poll.
type PendingCapture = (usize, oneshot::Sender<()>, oneshot::Receiver<()>);
#[derive(Clone, Default)]
struct CaptureBarrier(Arc<Mutex<Option<PendingCapture>>>);

struct CaptureHold {
    entered: Option<oneshot::Receiver<()>>,
    release: Option<oneshot::Sender<()>>,
}

impl CaptureBarrier {
    fn arm(&self, skip: usize) -> CaptureHold {
        let (entered, entry) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let mut state = self.0.lock().unwrap();
        assert!(state.is_none(), "capture gate already armed");
        *state = Some((skip, entered, released));
        CaptureHold {
            entered: Some(entry),
            release: Some(release),
        }
    }
}

impl CaptureHold {
    async fn entered(&mut self) {
        guarded(self.entered.take().unwrap()).await.unwrap();
    }
}

impl Drop for CaptureHold {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

struct CaptureTmux<C> {
    inner: C,
    barrier: CaptureBarrier,
}
type CaptureCall<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, TmuxError>> + Send + 'a>>;
macro_rules! capture_forward {
    ($method:ident <$($lt:lifetime),*> ($($arg:ident : $ty:ty),*) -> $result:ty) => {
        fn $method<'s, $($lt,)* 'async_trait>(&'s self, $($arg: $ty),*) -> CaptureCall<'async_trait, $result>
        where 's: 'async_trait, $($lt: 'async_trait,)* Self: 'async_trait {
            Box::pin(atm_tmux::TmuxClient::$method(&self.inner, $($arg),*))
        }
    };
}
impl<C: atm_tmux::TmuxClient> atm_tmux::TmuxClient for CaptureTmux<C> {
    fn raw_command<'s, 'c, 'a, 'v, 'async_trait>(
        &'s self,
        command: &'c str,
        args: &'a [&'v str],
    ) -> CaptureCall<'async_trait, String>
    where
        's: 'async_trait,
        'c: 'async_trait,
        'a: 'async_trait,
        'v: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let hold = if args.contains(&"ATM-CAPTURE-v1") {
                let mut state = self.barrier.0.lock().unwrap();
                match state.as_mut() {
                    Some((skip, _, _)) if *skip == 0 => state.take(),
                    Some((skip, _, _)) => {
                        *skip -= 1;
                        None
                    }
                    None => None,
                }
            } else {
                None
            };
            let result = self.inner.raw_command(command, args).await;
            if let Some((_, entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.await;
            }
            result
        })
    }
    capture_forward!(split_window<'a, 'b, 'c, 'd>(target: &'a str, size: &'b str, direction: atm_tmux::PaneDirection, command: Option<&'c str>, cwd: Option<&'d str>, detached: bool) -> String);
    capture_forward!(get_pane_cwd<'a>(pane: &'a str) -> Option<String>);
    capture_forward!(new_window<'a, 'b>(session: &'a str, command: Option<&'b str>) -> String);
    capture_forward!(kill_pane<'a>(pane: &'a str) -> ());
    capture_forward!(resize_pane<'a>(pane: &'a str, width: Option<u16>, height: Option<u16>) -> ());
    capture_forward!(send_keys<'a, 'b>(pane: &'a str, keys: &'b str) -> ());
    capture_forward!(paste_text<'a, 'b>(pane: &'a str, text: &'b str) -> ());
    capture_forward!(list_panes<>() -> Vec<PaneInfo>);
    capture_forward!(display_popup<'a, 'b, 'c>(width: &'a str, height: &'b str, command: &'c str) -> ());
    capture_forward!(select_pane<'a>(pane: &'a str) -> ());
    capture_forward!(capture_pane<'a>(pane: &'a str) -> Vec<String>);
    capture_forward!(new_session<'a>(name: &'a str) -> String);
}

/// How committed events reach history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fold {
    /// The message service's own fold loop, as in the daemon.
    Service,
    /// Nothing is folded until the test records `Applied` itself.
    Hand,
    /// Evidence and history are disabled.
    Off,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnreadableFixture {
    Plain,
    RebindBeforeNote,
    RecordedManager,
}

/// A real organisation writer whose appends stay in memory and pass a gate,
/// one `Applied` writer (the service's fold loop, or the test by hand), the
/// real control actor over per-pane tmux scripts and, for the attempt tests,
/// the real agent service with a pi or unbound Codex agent on %1.
struct Rig {
    org: OrgHandle,
    rt: MessageRuntime,
    tmux: ScriptedTmuxClient,
    /// The control actor's client: `tmux`, with a paste's or a key's return
    /// held or failed when a test arms it.
    tmux_gate: GatedTmux,
    capture_barrier: CaptureBarrier,
    /// Raw-call completion generation and the remaining scripted reads.
    read_events: watch::Receiver<(u64, usize)>,
    /// Keeps the service (the fold loop) alive.
    messages: Option<MessageHandle>,
    /// Every committed envelope from the first one on.
    committed: broadcast::Receiver<Arc<Envelope>>,
    /// Zero permits hold every append after it was entered.
    gate: Arc<Semaphore>,
    /// The sequence of each append, sent when it is entered.
    entered: mpsc::UnboundedReceiver<u64>,
    /// Each stops one dependency alone.
    org_stop: CancellationToken,
    registry_stop: CancellationToken,
    registry_tasks: Option<crate::registry::RegistryTasks>,
    cancel: CancellationToken,
    snapshot_clones: Arc<AtomicUsize>,
}

impl Rig {
    /// `agent` seeds `demo/worker` (pi, Ready, bound to `s1` on %1) and runs
    /// the agent service over it. `scheduler` runs the service's recipient
    /// jobs with these effects; without it a test is the recipient slot.
    async fn start(
        fold: Fold,
        agent: bool,
        policy: DeliveryPolicy,
        scheduler: Option<Effects>,
    ) -> Self {
        Self::start_at(0, fold, agent, policy, scheduler).await
    }

    /// As `start`, on a log whose last sequence is `base`: the first event
    /// is `base + 1`, so a message can have the id a real capture shows.
    /// History is given `base` events of no known kind first, as it folds
    /// every sequence. Only with the test folding: the message service
    /// keeps a projection of its own, which starts at zero.
    async fn start_at(
        base: u64,
        fold: Fold,
        agent: bool,
        policy: DeliveryPolicy,
        scheduler: Option<Effects>,
    ) -> Self {
        Self::start_with_harness(
            base,
            fold,
            agent,
            policy,
            scheduler,
            Harness::Pi,
            UnreadableFixture::Plain,
        )
        .await
    }

    /// The Codex variant starts Ready after a clear: no binding or registry
    /// row, but the old session is excluded from the first-prompt scope.
    async fn start_with_harness(
        base: u64,
        fold: Fold,
        agent: bool,
        policy: DeliveryPolicy,
        scheduler: Option<Effects>,
        harness: Harness,
        unreadable: UnreadableFixture,
    ) -> Self {
        let gate = Arc::new(Semaphore::new(1));
        let (enter, entered) = mpsc::unbounded_channel();
        let (requests, receive) = mpsc::channel::<Request>(64);
        let (health, status) = watch::channel(Ok(base));
        let (committed, _) = broadcast::channel(1024);
        let cancel = CancellationToken::new();
        let org_stop = cancel.child_token();
        let next = Arc::new(AtomicU64::new(base));
        let held = gate.clone();
        let snapshot_clones = Arc::new(AtomicUsize::new(0));
        let actor = crate::org::actor::run(
            OrgState::default(),
            receive,
            health,
            committed.clone(),
            org_stop.clone(),
            move |_envelope: Envelope| {
                let seq = next.fetch_add(1, Ordering::SeqCst) + 1;
                let held = held.clone();
                let enter = enter.clone();
                async move {
                    let _ = enter.send(seq);
                    let _open = held.acquire().await.unwrap();
                    Ok::<u64, EventLogError>(seq)
                }
            },
        );
        tokio::spawn(crate::org::actor::SNAPSHOT_CLONES.scope(snapshot_clones.clone(), actor));
        // Opt-in FIFO seam for the race probe only. Other rigs talk to the
        // writer directly, including tests about its queue being full.
        let requests = if unreadable == UnreadableFixture::RebindBeforeNote {
            let (routed, mut proxy) = mpsc::channel::<Request>(64);
            tokio::spawn(async move {
                let mut rebind = true;
                while let Some(request) = proxy.recv().await {
                    if rebind
                        && matches!(&request, Request::Execute { command, .. }
                        if matches!(command.as_ref(), OrgCommand::SendMessage(content)
                            if content.body.starts_with("atm cannot read ")))
                    {
                        rebind = false;
                        let (reply, done) = oneshot::channel();
                        requests
                            .send(Request::Execute {
                                command: Box::new(OrgCommand::SessionBound {
                                    agent_id: worker(),
                                    session_id: SessionId::new("new-session"),
                                }),
                                now: utc(),
                                caller_pane: None,
                                stamp_notices: false,
                                reply,
                            })
                            .await
                            .unwrap();
                        done.await.unwrap().unwrap();
                    }
                    if requests.send(request).await.is_err() {
                        break;
                    }
                }
            });
            routed
        } else {
            requests
        };
        let org = OrgHandle {
            requests,
            health: status,
            committed: committed.clone(),
            reads: None,
        };
        // Subscribed before the first commit, so both see every event.
        let (events, folding) = (committed.subscribe(), committed.subscribe());
        let registry_stop = cancel.child_token();
        let (registry, registry_tasks) =
            crate::registry::spawn_registry_with_cancel(registry_stop.clone());
        let tmux = ScriptedTmuxClient::new();
        let tmux_gate = GatedTmux::new(tmux.clone());
        let (read_done, read_events) = watch::channel((0_u64, 0_usize));
        let read_script = tmux.clone();
        let capture_barrier = CaptureBarrier::default();
        let client = ObservedTmux {
            inner: CaptureTmux {
                inner: tmux_gate.clone(),
                barrier: capture_barrier.clone(),
            },
            on_raw: Arc::new(move |_, pending| {
                if !pending {
                    let remaining = read_script.pending_reads(&pane()).unwrap();
                    read_done.send_modify(|event| {
                        event.0 = event.0.wrapping_add(1);
                        event.1 = remaining;
                    });
                }
            }),
        };
        let (control, _task) = spawn_control(
            Box::new(client),
            registry.clone(),
            org.clone(),
            cancel.clone(),
        );
        let agents = if agent {
            let codex = harness == Harness::Codex;
            let role = harness.short_tag();
            let recorded_manager = unreadable == UnreadableFixture::RecordedManager;
            // This fixture deliberately has no usable role path: the resolver
            // uses the recorded manager without an OS read on a paused clock.
            let (root, manager) = if recorded_manager {
                ("recorded-manager-fixture", "manager='lead'\n")
            } else {
                ("/demo", "")
            };
            let mut seed = vec![
                OrgCommand::RegisterProject {
                    project_id: "demo".parse().unwrap(),
                    root: root.into(),
                    move_root: false,
                },
                OrgCommand::Up {
                    agent_id: worker(),
                    role: atm_org::parse_role(
                        "worker",
                        &format!("+++\nharness='{role}'\n{manager}+++\n"),
                    )
                    .unwrap(),
                },
                OrgCommand::PaneCreated {
                    agent_id: worker(),
                    pane: pane().to_string(),
                },
                OrgCommand::SessionBound {
                    agent_id: worker(),
                    session_id: SessionId::new(if codex { "old" } else { "s1" }),
                },
            ];
            if recorded_manager {
                let lead: AgentId = "demo/lead".parse().unwrap();
                seed.extend([
                    OrgCommand::Up {
                        agent_id: lead.clone(),
                        role: atm_org::parse_role("lead", &format!("+++\nharness='{role}'\n+++\n"))
                            .unwrap(),
                    },
                    OrgCommand::Down {
                        agent_id: lead,
                        reason: "not started in fixture".into(),
                    },
                ]);
            }
            if codex {
                seed.extend([
                    OrgCommand::Clear { agent_id: worker() },
                    OrgCommand::EditorReady { agent_id: worker() },
                ]);
            }
            for command in seed {
                org.execute(command, utc()).await.unwrap();
            }
            if !codex {
                let mut row = row("s1");
                row.harness = harness;
                registry.register(row).await.unwrap();
            }
            // The agent service's check of the pane when it starts.
            let idle = match harness {
                Harness::Codex => codex_frame(CODEX_IDLE),
                Harness::ClaudeCode => observer::claude_resize_frame(40),
                _ => pi(IDLE),
            };
            tmux.script_inspect(&pane(), Some(&idle.inspection))
                .unwrap();
            // The restart pass captures only with a live harness row: Pi
            // has one; the unbound Codex editor does not yet.
            if !codex {
                tmux.script_capture(&idle).unwrap();
            }
            let (agents, _task) = spawn_agents_with(
                org.clone(),
                registry.clone(),
                control.clone(),
                cancel.child_token(),
                // The pane's processes: a shell with job control (the pane's
                // root) running pi as its foreground job. The agent service
                // pins pi from that when it starts.
                Arc::new(|_| {
                    Box::pin(async {
                        Some(crate::org::agent_flow::ProcFacts {
                            process_group: 100,
                            foreground_group: 150,
                            system_shell: true,
                            children: 1,
                            name: "zsh".into(),
                        })
                    })
                }),
                Arc::new(|_| None),
                policy.settings().readiness_timeout,
            );
            guarded(agents.reconciled()).await.unwrap();
            assert_eq!(tmux.pending_reads(&pane()).unwrap(), 0);
            let baseline = match harness {
                Harness::Codex => codex_baseline(),
                Harness::ClaudeCode => PaneBaseline::adopted(100)
                    .with_harness("claude".into())
                    .unwrap(),
                _ => baseline(),
            };
            agents.record_baseline(worker(), "%1", baseline);
            agents
        } else {
            AgentHandle::disabled("no agent service in this rig")
        };
        let clock = MessageClock::new(Instant::now(), utc());
        let (evidence, history) = if fold == Fold::Off {
            (
                MessageEvidence::disabled(clock, "evidence is off"),
                MessageHistoryHandle::disabled("history is off"),
            )
        } else {
            (
                MessageEvidence::new(clock),
                MessageHistoryHandle::new(0, utc(), policy.clone()).unwrap(),
            )
        };
        let rt = MessageRuntime::new(
            org.clone(),
            registry,
            control,
            agents,
            evidence,
            history,
            policy,
            cancel.child_token(),
        );
        assert!(base == 0 || fold == Fold::Hand);
        for seq in 1..=base {
            let (at, event) = (utc(), None);
            let earlier = HistoryUpdate::Applied { seq, at, event };
            rt.history.record(earlier, at).unwrap();
        }
        let messages = if fold == Fold::Hand {
            None
        } else {
            let (messages, _task) = spawn_service_for_test(rt.clone(), events, 0, scheduler);
            if fold == Fold::Service {
                guarded(messages.initialized()).await.unwrap();
            }
            Some(messages)
        };
        Self {
            org,
            rt,
            tmux,
            tmux_gate,
            capture_barrier,
            read_events,
            messages,
            committed: folding,
            gate,
            entered,
            org_stop,
            registry_stop,
            registry_tasks: Some(registry_tasks),
            cancel,
            snapshot_clones,
        }
    }

    fn snapshot_clones(&self) -> usize {
        self.snapshot_clones.load(Ordering::Relaxed)
    }

    /// No agent service: for the tests of the rig's own parts.
    async fn bare(fold: Fold) -> Self {
        Self::start(fold, false, DeliveryPolicy::default(), None).await
    }

    /// The worker, with the service folding.
    async fn attempt() -> Self {
        Self::start(Fold::Service, true, DeliveryPolicy::default(), None).await
    }

    /// The worker, with the test folding.
    async fn hand() -> Self {
        Self::start(Fold::Hand, true, DeliveryPolicy::default(), None).await
    }

    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        self.rt.clock.now().unwrap()
    }

    /// Execute on the writer; the committed sequence, not yet folded.
    async fn commit(&self, command: OrgCommand) -> u64 {
        let committed = guarded(self.org.execute(command, utc())).await.unwrap();
        committed.last().unwrap().seq
    }

    /// Wait until the service has folded `seq` into history.
    async fn folded(&self, seq: u64) {
        guarded(self.rt.history.folded(seq)).await.unwrap();
    }

    /// Record one committed envelope as applied, as the service's loop does.
    fn apply(&self, envelope: &Envelope) {
        let applied = HistoryUpdate::Applied {
            seq: envelope.seq,
            at: envelope.ts,
            event: OrgEvent::from_parts(&envelope.kind, &envelope.body).unwrap(),
        };
        self.rt.history.record(applied, envelope.ts).unwrap();
    }

    /// By hand: fold everything committed so far.
    fn fold(&mut self) {
        while let Ok(envelope) = self.committed.try_recv() {
            self.apply(&envelope);
        }
    }

    /// By hand: from here on, fold every event as it is committed.
    fn fold_rest(&mut self) {
        self.fold();
        let mut events = self.committed.resubscribe();
        let history = self.rt.history.clone();
        tokio::spawn(async move {
            while let Ok(envelope) = events.recv().await {
                let applied = HistoryUpdate::Applied {
                    seq: envelope.seq,
                    at: envelope.ts,
                    event: OrgEvent::from_parts(&envelope.kind, &envelope.body).unwrap(),
                };
                history.record(applied, envelope.ts).unwrap();
            }
        });
    }

    /// The next committed envelope, in order.
    async fn committed(&mut self) -> Arc<Envelope> {
        guarded(self.committed.recv()).await.unwrap()
    }

    /// The next committed event of a message, skipping every other kind.
    async fn message_event(&mut self) -> OrgEvent {
        loop {
            let envelope = self.committed().await;
            if envelope.kind.starts_with("msg.") {
                return OrgEvent::from_parts(&envelope.kind, &envelope.body)
                    .unwrap()
                    .unwrap();
            }
        }
    }

    /// A project with `demo/worker` bound to session `s1` on %1; the last
    /// committed sequence, not yet folded. For a rig without the agent.
    async fn seed(&self) -> u64 {
        self.commit(OrgCommand::RegisterProject {
            project_id: "demo".parse().unwrap(),
            root: "/demo".into(),
            move_root: false,
        })
        .await;
        self.commit(OrgCommand::Adopt {
            agent_id: worker(),
            pane: pane().to_string(),
            session_id: Some("s1".into()),
        })
        .await
    }

    fn message(to: AgentId) -> OrgCommand {
        OrgCommand::SendMessage(MessageContent {
            delivery_notice: None,
            from: Address::Owner,
            to: Address::Agent(to),
            kind: MessageKind::Note,
            body: "the body never reaches a terminal".into(),
            attachments: vec![],
            task: None,
            post: None,
        })
    }

    /// A message for the worker, folded, and the worker's pane observed just
    /// now as the executor will see it: idle, empty, unfocused.
    async fn queue_message(&mut self) -> MessageId {
        self.queue_observed_message(idle_observation()).await
    }

    async fn queue_observed_message(&mut self, observation: RecipientObservation) -> MessageId {
        self.queue_observed(Rig::message(worker()), observation)
            .await
    }

    /// As `queue_observed_message`, for the message `send` sends.
    async fn queue_observed(
        &mut self,
        send: OrgCommand,
        observation: RecipientObservation,
    ) -> MessageId {
        let seq = self.commit(send).await;
        if self.messages.is_some() {
            self.folded(seq).await;
        } else {
            self.fold();
        }
        let observed = HistoryUpdate::Observed {
            recipient: worker(),
            observation,
        };
        self.rt.history.record(observed, self.now()).unwrap();
        // The recipient's job consumes the wait it reads: the hold clock runs.
        let id = MessageId::new(seq);
        let waiting = HistoryUpdate::Consumed {
            id,
            step: self.step(id),
        };
        self.rt.history.record(waiting, self.now()).unwrap();
        assert!(self.snapshot(id).live.hold_since.is_some());
        id
    }

    /// As `queue_message`, then the stable-idle time passes: the policy's
    /// next step for the message is the first paste.
    async fn ready_message(&mut self) -> MessageId {
        let id = self.queue_message().await;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(self.step(id), DeliveryStep::PasteNow { attempt: 1 });
        id
    }

    /// As `ready_message`, for the worker's start line.
    async fn ready_start_line(&mut self) -> MessageId {
        let line = OrgCommand::SendMessage(crate::org::start_line::start_line(&worker()));
        let id = self.queue_observed(line, idle_observation()).await;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(self.step(id), DeliveryStep::PasteNow { attempt: 1 });
        id
    }

    /// Copy evidence's facts for the message into history, as the
    /// recipient's job does before each of its evaluations.
    fn copy_evidence(&self, id: MessageId) {
        let evidence = self.rt.evidence.snapshot(id).unwrap();
        let copy = HistoryUpdate::Evidence {
            id,
            receipt: evidence.receipt,
            probably_landed: evidence.probably_landed,
        };
        self.rt.history.record(copy, self.now()).unwrap();
    }

    fn snapshot(&self, id: MessageId) -> DeliverySnapshot {
        self.rt.history.snapshot(id, self.now()).unwrap()
    }

    /// The policy's answer for the message now, on history as it is.
    fn step(&self, id: MessageId) -> DeliveryStep {
        let snapshot = self.snapshot(id);
        next_delivery(
            &snapshot.message,
            &snapshot.live,
            self.now(),
            &self.rt.policy,
        )
        .unwrap()
    }

    /// One capture, or one guarded input's capture, per frame, in order.
    fn script(&self, frames: &[PaneCapture]) {
        for frame in frames {
            self.tmux.script_capture(frame).unwrap();
        }
    }

    /// Scripted reads of %1 nobody has consumed: three per frame.
    fn reads(&self) -> usize {
        self.tmux.pending_reads(&pane()).unwrap()
    }

    async fn capture_consumed_since(&self, generation: u64) {
        let mut completed = self.read_events.clone();
        guarded(completed.wait_for(|event| event.0 != generation && event.1 == 0))
            .await
            .unwrap();
        assert_eq!(self.reads(), 0, "cleanup has not consumed its capture");
    }

    /// Run the executor once for the message, as the recipient's slot.
    fn spawn_deliver(&self, id: MessageId) -> JoinHandle<Result<(), MessageError>> {
        let deadline = Instant::now() + ATTEMPT_WORK_BUDGET;
        spawn_polled(deliver(self.rt.clone(), id, deadline))
    }

    async fn deliver(&self, id: MessageId) -> Result<(), MessageError> {
        guarded(self.spawn_deliver(id)).await.unwrap()
    }

    /// Hold the worker and its pane under another reservation until the
    /// returned sender is used: an attempt started meanwhile parks.
    async fn park(&self) -> oneshot::Sender<()> {
        let (holding, held) = oneshot::channel();
        let (release, released) = oneshot::channel::<()>();
        let request = ReservationRequest::new(
            worker(),
            Some(pane()),
            ReservationKind::Observe,
            WaitPolicy::Wait,
            Instant::now() + ATTEMPT_WORK_BUDGET,
        );
        let control = self.rt.control.clone();
        tokio::spawn(async move {
            let work = move |_: Reservation| async move {
                let _ = holding.send(());
                let _ = released.await;
                Ok::<_, ReservationError>(())
            };
            control.run_reserved(request, work, no_cleanup).await
        });
        guarded(held).await.unwrap();
        release
    }

    /// spawn_deliver polls the actual executor through registration before
    /// spawning: registration precedes its first await (the reservation).
    async fn admission_requested(&self, id: MessageId) {
        assert!(self.rt.evidence.snapshot(id).is_ok());
    }

    /// An arm is a retained evidence event, including an event before this wait.
    async fn armed_since(&self, changes: u64) {
        let mut evidence = self.rt.evidence.subscribe();
        guarded(evidence.wait_for(|current| *current != changes))
            .await
            .unwrap();
        assert_ne!(
            self.wakes(),
            changes,
            "the executor has not armed its scope"
        );
    }

    /// Evidence's change counter: an arm moves it.
    fn wakes(&self) -> u64 {
        *self.rt.evidence.subscribe().borrow()
    }

    /// Hold every later append once it is entered; `entered` then yields the
    /// held append's sequence, not an earlier one's.
    fn hold(&mut self) {
        self.gate.forget_permits(usize::MAX);
        while self.entered.try_recv().is_ok() {}
    }

    fn release(&self) {
        self.gate.add_permits(1);
    }

    /// The sequence of the next append the writer enters.
    async fn entered(&mut self) -> u64 {
        guarded(self.entered.recv()).await.unwrap()
    }

    /// What tmux was asked to change: everything but the scripted reads.
    fn effects(&self) -> Vec<MockCall> {
        (self.tmux.mock().calls().into_iter())
            .filter(|call| !matches!(call, MockCall::RawCommand { .. }))
            .collect()
    }

    fn pastes(&self) -> usize {
        (self.effects().iter())
            .filter(|call| matches!(call, MockCall::PasteText { .. }))
            .count()
    }

    fn keys(&self) -> usize {
        (self.effects().iter())
            .filter(|call| matches!(call, MockCall::SendKeys { .. }))
            .count()
    }

    /// The paste and the Enter of one whole attempt, and nothing else.
    fn typed(&self, id: MessageId) -> bool {
        self.effects()
            == [
                MockCall::PasteText {
                    pane: "%1".into(),
                    text: inbox_reference(id),
                },
                MockCall::SendKeys {
                    pane: "%1".into(),
                    keys: "Enter".into(),
                },
            ]
    }

    /// The next audit of an input: the executor's Enter call has returned.
    /// Waiting for it lets the paused clock run on to that Enter, through
    /// the control actor's capture pacing, and no further.
    async fn audited(&mut self) -> Arc<Envelope> {
        loop {
            let envelope = self.committed().await;
            if envelope.kind == "control.sent" {
                return envelope;
            }
        }
    }

    /// Let the paused clock run, a guard poll at a time, until the reference
    /// is pasted. The executor is then parked on a timer before its next
    /// capture: what the test does next comes before that capture.
    async fn pasted(&self) {
        for _ in 0..100 {
            for _ in 0..100 {
                if self.pastes() == 1 {
                    // tmux has the paste; the executor has yet to hear of
                    // it. With the clock standing still it runs on to the
                    // pacing timer of its first look and no further.
                    for _ in 0..100 {
                        tokio::task::yield_now().await;
                    }
                    return;
                }
                tokio::task::yield_now().await;
            }
            tokio::time::advance(self.rt.policy.settings().guard_poll_interval).await;
        }
        panic!("the reference was never pasted");
    }

    /// The worker's session reports a prompt it was given.
    fn prompt(&self, session: &str, text: String) {
        let prompt = LifecycleEvent::PromptSubmit { prompt: Some(text) };
        (self.rt.evidence)
            .observe(&SessionId::new(session), Some("%1"), Harness::Pi, &prompt)
            .unwrap();
    }

    fn reservation(&self) -> ReservationRequest {
        ReservationRequest::new(
            worker(),
            Some(pane()),
            ReservationKind::Delivery,
            WaitPolicy::Wait,
            Instant::now() + ATTEMPT_WORK_BUDGET,
        )
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.tmux_gate.release();
    }
}

/// A real idle pi editor, `-e -N` with tmux's padding. The adapter's fixture
/// README has its `Captured:` line, which `body` removes.
const IDLE: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_styled_p1_A-ready-120x40_1.5.0.txt"
);

/// What is recorded about %1: its root process, and pi as its harness.
fn baseline() -> PaneBaseline {
    PaneBaseline::adopted(100)
        .with_harness("pi".into())
        .unwrap()
}

/// %1 as tmux reports it with pi in the foreground: a styled capture of an
/// adapter fixture, tagged for the worker, no client focused on the pane.
fn pi(fixture: &str) -> PaneCapture {
    replay_pi(pane_frame(fixture), Harness::Pi)
}

fn pane_frame(fixture: &str) -> PaneCapture {
    let text = body(fixture);
    let inspection = PaneInspection::new(
        PaneInfo {
            pane_id: pane().to_string(),
            session_name: "private".into(),
            window_index: 0,
            pane_pid: 100,
            width: 120,
            height: text.lines().count() as u16,
            is_active: true,
        },
        Some(worker().to_string()),
        false,
        false,
        Some(true),
        0,
        0,
    )
    .with_foreground_process(None, Some("pi".into()));
    PaneCapture::new(text.into(), inspection, CaptureFormat::Ansi).with_focus(Some(false))
}

fn with(mut capture: PaneCapture, change: impl FnOnce(&mut PaneCapture)) -> PaneCapture {
    change(&mut capture);
    capture
}

/// The owner's client is on the pane: every delivery guard refuses.
fn focused() -> PaneCapture {
    with(pi(IDLE), |capture| capture.focused = Some(true))
}

/// Synthetic: the idle frame with its first row replaced by `row`, for the
/// neutral token check, which reads no editor.
fn showing(row: &str) -> PaneCapture {
    with(pi(IDLE), |capture| {
        let rest = capture.text.split_once('\n').unwrap().1;
        capture.text = format!("{row}\n{rest}");
    })
}

/// A real pi editor holding a draft that is not the reference: `/new`.
const DRAFT: &str =
    include_str!("../../../atm-pi-adapter/tests/fixtures/screen_p5_120x40-staged_1.5.0.styled.txt");

/// Synthetic: that real frame with its draft replaced by `draft`, for the
/// order of the executor's steps. What each harness really shows with the
/// reference staged is the adapters' own fixtures' to say.
fn drafted(draft: &str) -> PaneCapture {
    let capture = with(pane_frame(DRAFT), |capture| {
        assert_eq!(capture.text.matches("/new").count(), 1);
        capture.text = capture.text.replace("/new", draft);
    });
    replay_pi(capture, Harness::Pi)
}

/// The reference of `id` as the editor's draft, which the real pi matcher
/// and the real dispatch read as staged, with nothing else in the way.
fn staged(id: MessageId) -> PaneCapture {
    let (capture, reference) = (drafted(&inbox_reference(id)), inbox_reference(id));
    let screen = agent_screen(Harness::Pi).unwrap();
    assert_eq!(screen.staged(&capture, &baseline(), &reference), Some(true));
    let facts = screen.facts(&capture, &baseline());
    assert_eq!(
        (facts.input, facts.turn, facts.dialog),
        (InputState::Draft, TurnState::NotRunning, DialogState::None)
    );
    capture
}

/// Real Codex 0.167.0 fresh editor for the startup inspection (no capture).
/// Provenance is recorded with the adapter's fixture. No harness process is
/// started.
const CODEX_IDLE: &str = include_str!(
    "../../../atm-codex-adapter/tests/fixtures/screen_styled_u5b_rich-fresh_0.167.0.txt"
);
const CODEX_EMPTY: &str = include_str!(
    "../../../atm-codex-adapter/tests/fixtures/screen_p3_120x40-r1-C-u-empty_0.167.0.styled.txt"
);
const CODEX_STAGED: &str = include_str!(
    "../../../atm-codex-adapter/tests/fixtures/screen_p3_120x40-r1-C-u-staged_0.167.0.styled.txt"
);

fn codex_baseline() -> PaneBaseline {
    PaneBaseline::adopted(100)
        .with_harness("codex".into())
        .unwrap()
}

fn codex_frame(fixture: &str) -> PaneCapture {
    with(pane_frame(fixture), |capture| {
        capture.inspection.foreground_command = Some("codex".into());
    })
}

async fn ready_unbound_codex() -> (Rig, MessageId) {
    // Six seed events, then the message whose real staged frame is m123456.
    let mut rig = Rig::start_with_harness(
        123_449,
        Fold::Hand,
        true,
        DeliveryPolicy::default(),
        None,
        Harness::Codex,
        UnreadableFixture::Plain,
    )
    .await;
    let recipient = rig.rt.agents.recipient(&worker()).await.unwrap();
    assert_eq!(recipient.status, AgentStatus::Ready);
    assert_eq!(recipient.harness, Harness::Codex);
    assert!(recipient.session_id.is_none() && recipient.session.is_none());
    assert_eq!(recipient.excluded, Some(SessionId::new("old")));
    let observation = observation(&recipient, &codex_frame(CODEX_EMPTY), None).unwrap();
    let id = rig.queue_observed_message(observation).await;
    assert_eq!(id, MessageId::new(123_456));
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 1 });
    (rig, id)
}

/// The worker's pane as the executor converts the idle frame, for history.
fn idle_observation() -> RecipientObservation {
    let capture = pi(IDLE);
    let facts = (agent_screen(Harness::Pi).unwrap()).facts(&capture, &baseline());
    assert_eq!(
        (facts.input, facts.turn, facts.dialog.clone()),
        (InputState::Empty, TurnState::NotRunning, DialogState::None)
    );
    let session = SessionObservation {
        id: SessionId::new("s1"),
        harness: Harness::Pi,
        status: SessionStatus::Idle,
        last_event_at: None,
    };
    recipient_observation(&capture, Some(session), facts).unwrap()
}

/// The scope the executor arms for the worker's attempt at `attempt_seq`.
fn scope(id: MessageId, attempt_seq: u64) -> AttemptScope {
    AttemptScope {
        message_id: id,
        attempt_seq,
        recipient: worker(),
        pane: pane(),
        harness: Harness::Pi,
        session_id: Some(SessionId::new("s1")),
        excluded_sessions: HashSet::new(),
    }
}

/// An eight-row viewport of %1 with `tag` as its pane-local agent tag.
fn frame(tag: &str) -> PaneCapture {
    let inspection = PaneInspection::new(
        PaneInfo {
            pane_id: pane().to_string(),
            session_name: "private".into(),
            window_index: 0,
            pane_pid: 100,
            width: 40,
            height: 8,
            is_active: true,
        },
        Some(tag.into()),
        false,
        false,
        Some(true),
        0,
        0,
    );
    PaneCapture::new("\n".repeat(8), inspection, CaptureFormat::Ansi).with_focus(Some(false))
}

async fn no_cleanup(_: Reservation, _: Completion) -> Result<(), ReservationError> {
    Ok(())
}

/// The real actor's refusals of one guarded call, read through `certainty`:
/// a refusing predicate and a foreign tag send nothing and are NotStarted.
/// The same calls on an allowing frame type exactly once each, so the zero
/// counts above are not an idle actor.
#[tokio::test(start_paused = true)]
async fn refused_guarded_input_sends_nothing_and_is_not_started() {
    let rig = Rig::bare(Fold::Service).await;
    let tmux = rig.tmux.clone();
    let reference = inbox_reference(MessageId::new(123));
    let text = reference.clone();
    let refused = guarded(rig.rt.control.run_reserved(
        rig.reservation(),
        move |r| async move {
            let agent = r.agent().clone();
            let mut refused = Vec::new();
            for (tag, allow) in [("demo/worker", false), ("demo/other", true)] {
                tmux.script_capture(&frame(tag)).unwrap();
                let paste = r
                    .paste_guarded(
                        &pane(),
                        agent.clone(),
                        text.clone(),
                        CaptureFormat::Ansi,
                        move |_| allow,
                    )
                    .await;
                tmux.script_capture(&frame(tag)).unwrap();
                let enter = r
                    .keys_guarded(
                        &pane(),
                        agent.clone(),
                        PaneKey::Enter,
                        CaptureFormat::Ansi,
                        move |_| allow,
                    )
                    .await;
                refused.extend([paste.unwrap_err(), enter.unwrap_err()]);
            }
            let sent = tmux.mock().calls().len();
            tmux.script_capture(&frame("demo/worker")).unwrap();
            r.paste_guarded(&pane(), agent.clone(), text, CaptureFormat::Ansi, |_| true)
                .await?;
            tmux.script_capture(&frame("demo/worker")).unwrap();
            r.keys_guarded(&pane(), agent, PaneKey::Enter, CaptureFormat::Ansi, |_| {
                true
            })
            .await?;
            Ok::<_, ReservationError>((refused, sent))
        },
        no_cleanup,
    ))
    .await
    .unwrap();

    let (refused, _) = &refused;
    assert!(
        matches!(
            refused.as_slice(),
            [
                ReservationError::ScreenChanged { .. },
                ReservationError::ScreenChanged { .. },
                ReservationError::TagMismatch { .. },
                ReservationError::TagMismatch { .. },
            ]
        ),
        "{refused:?}"
    );
    for error in refused {
        assert_eq!(certainty(error), NOT_STARTED, "{error:?}");
    }
    // Only the two allowed calls reached the pane: one paste, then one Enter.
    assert_eq!(
        rig.effects(),
        [
            MockCall::PasteText {
                pane: "%1".into(),
                text: reference,
            },
            MockCall::SendKeys {
                pane: "%1".into(),
                keys: "Enter".into(),
            },
        ]
    );
    assert_eq!(rig.tmux.pending_reads(&pane()).unwrap(), 0);
}

/// With evidence and history disabled the executor has nothing to arm, so it
/// must leave the organisation log and the pane alone, whatever it answers.
#[tokio::test(start_paused = true)]
async fn deliver_without_evidence_and_history_has_no_effect() {
    let mut rig = Rig::bare(Fold::Off).await;
    rig.seed().await;
    let seq = rig.commit(Rig::message(worker())).await;
    let before = rig.org.status().unwrap();
    assert_eq!(before, seq);
    while rig.entered.try_recv().is_ok() {}

    let delivered = guarded(deliver(
        rig.rt.clone(),
        MessageId::new(seq),
        Instant::now() + ATTEMPT_WORK_BUDGET,
    ))
    .await;

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    // A snapshot is answered after every command accepted before it.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    assert!(rig.entered.try_recv().is_err(), "an append was entered");
    assert!(rig.tmux.mock().calls().is_empty());
}

/// The gate the attempt tests stand on: a held append is entered and not
/// committed, and releasing it commits and folds exactly that one event.
#[tokio::test(start_paused = true)]
async fn held_append_commits_exactly_once_when_released() {
    let mut rig = Rig::bare(Fold::Service).await;
    let before = rig.seed().await;
    rig.folded(before).await;
    rig.hold();

    let org = rig.org.clone();
    let write = tokio::spawn(async move { org.execute(Rig::message(worker()), utc()).await });
    assert_eq!(rig.entered().await, before + 1);
    // Entered, and held: nothing is committed, so nothing can be folded.
    assert_eq!(rig.org.status().unwrap(), before);
    assert!(!write.is_finished());

    rig.release();
    let committed = guarded(write).await.unwrap().unwrap();
    assert_eq!(
        committed.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [before + 1]
    );
    rig.folded(before + 1).await;
    assert_eq!(rig.org.status().unwrap(), before + 1);
    assert!(
        rig.entered.try_recv().is_err(),
        "a second append was entered"
    );
}

// ---------------------------------------------------------------------------
// One attempt, up to its single guarded paste
// ---------------------------------------------------------------------------
//
// Each test scripts the frames the executor may read, in order: its first
// capture, the paste guard's, and cleanup's token capture after a paste that
// may have typed. Unconsumed reads are counted, three per frame: they show
// which of those calls were made at all.

/// The attempt's event is appended and folded before anything is armed or
/// typed. Both gates are held in turn; released, exactly one paste follows.
#[tokio::test(start_paused = true)]
async fn attempt_append_precedes_paste() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    let reference = inbox_reference(id);
    // The first capture, the paste guard's; then tmux fails the first look
    // at the editor, which ends the attempt, and cleanup's token capture.
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let (before, armed) = (rig.org.status().unwrap(), rig.wakes());
    rig.hold();
    let attempt = rig.spawn_deliver(id);

    // The append is entered and held: nothing is committed, armed or typed.
    assert_eq!(rig.entered().await, before + 1);
    assert_eq!(rig.org.status().unwrap(), before);
    assert_eq!((rig.pastes(), rig.reads(), rig.wakes()), (0, 3, armed));

    // Committed, and not folded: still nothing.
    rig.release();
    let envelope = rig.committed().await;
    assert_eq!(
        (envelope.seq, envelope.kind.as_str()),
        (before + 1, "msg.delivery_attempted")
    );
    assert_eq!((rig.pastes(), rig.reads(), rig.wakes()), (0, 3, armed));

    // Folded: armed, and exactly one paste, of the reference alone.
    rig.apply(&envelope);
    let delivered = guarded(attempt).await.unwrap();
    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Control(_)))
        ),
        "{delivered:?}"
    );
    assert_eq!(
        rig.effects(),
        [MockCall::PasteText {
            pane: "%1".into(),
            text: reference,
        }]
    );
    assert_ne!(rig.wakes(), armed);
    assert_eq!(rig.reads(), 0);
    // The paste was applied and the editor could not be read after it:
    // held, and nothing written after the attempt.
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    // The executor consumed its PasteNow: the wait's hold clock is reset.
    assert_eq!(snapshot.live.hold_since, None);
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

#[tokio::test(start_paused = true)]
async fn a_parked_attempt_cannot_paste_a_save_failed_at_rebind() {
    let mut rig = Rig::hand().await;
    let save =
        crate::org::agent_handover::save_request(&worker(), std::path::Path::new("worker.md"));
    let id = rig
        .queue_observed(OrgCommand::SendMessage(save), idle_observation())
        .await;
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 1 });
    rig.script(&[pi(IDLE)]);
    let mut held = rig.capture_barrier.arm(0);
    let delivery = rig.spawn_deliver(id);
    held.entered().await;
    rig.commit(OrgCommand::SessionBound {
        agent_id: worker(),
        session_id: "s2".into(),
    })
    .await;
    // History deliberately lags the writer: work still sees the old PasteNow.
    let mut writes = rig.committed.resubscribe();
    drop(held);
    let result = tokio::select! {
        result = guarded(delivery) => result.unwrap(),
        write = writes.recv() => panic!("writer admitted stale attempt: {:?}", write.unwrap()),
    };
    assert!(
        matches!(result, Err(MessageError::Conflict(reason)) if reason == format!("message {id} attempt 1 was not committed by this run"))
    );
    assert_eq!((rig.pastes(), rig.keys()), (0, 0));
}

/// The log already holds this attempt and history has not folded it: the
/// policy still answers `PasteNow { 1 }`, the writer has nothing new to
/// commit, and an attempt without its own new event types nothing.
#[tokio::test(start_paused = true)]
async fn duplicate_noevent_attempt_never_pastes() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let logged = rig
        .commit(OrgCommand::DeliveryAttempted {
            message_id: id,
            attempt: 1,
            pane: "%1".into(),
        })
        .await;
    let armed = rig.wakes();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Conflict(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads(), rig.wakes()), (0, 3, armed));
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), logged);
    // The old attempt is not this run's to settle: no hold, no failure.
    rig.fold();
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, None);
}

/// Evidence refuses the arm (it already holds a later scope of the message):
/// history is not armed after it and nothing is typed. With the next test
/// this pins the order: evidence, then history, then input.
#[tokio::test(start_paused = true)]
async fn evidence_arm_precedes_history_arm_and_input() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    rig.rt.evidence.register(id, inbox_reference(id)).unwrap();
    rig.rt.evidence.arm(scope(id, u64::MAX)).unwrap();
    let before = rig.org.status().unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    // The attempt was committed, typed nothing and is failed for a retry.
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
    assert!(
        matches!(rig.step(id), DeliveryStep::RetryAt { .. }),
        "{:?}",
        rig.step(id)
    );
    // History holds no scope for the attempt: it takes a first arm that
    // differs from the executor's. It would refuse a second, different one.
    let other = AttemptScope {
        session_id: None,
        ..scope(id, before + 1)
    };
    let armed = HistoryUpdate::Armed { scope: other };
    rig.rt.history.record(armed, rig.now()).unwrap();
}

/// History refuses the arm after evidence took it (the attempt is already
/// armed there with another scope): evidence holds the executor's scope,
/// and nothing is typed.
#[tokio::test(start_paused = true)]
async fn history_arm_failure_has_zero_input() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let armed = rig.wakes();
    let attempt = rig.spawn_deliver(id);
    // Fold the attempt and arm it with another scope in one stretch, before
    // the executor runs again.
    let envelope = rig.committed().await;
    rig.apply(&envelope);
    let other = AttemptScope {
        session_id: None,
        ..scope(id, envelope.seq)
    };
    let foreign = HistoryUpdate::Armed {
        scope: other.clone(),
    };
    rig.rt.history.record(foreign, rig.now()).unwrap();
    rig.fold_rest();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Conflict(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    // Evidence was armed first, with exactly the executor's scope: it takes
    // that scope again and refuses another one for the same attempt.
    assert_ne!(rig.wakes(), armed);
    rig.rt.evidence.arm(scope(id, envelope.seq)).unwrap();
    assert!(matches!(
        rig.rt.evidence.arm(other),
        Err(MessageError::Refused(_))
    ));
    // Nothing was typed, so the attempt is failed for a retry.
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
}

/// A Ready Codex editor after clear has no session yet. Its first attempt
/// must arm both stores lazily and keep the excluded pre-clear session;
/// only a new session's exact prompt may confirm the one pasted reference.
#[tokio::test(start_paused = true)]
async fn unbound_codex_attempt_keeps_the_excluded_session_in_both_scopes() {
    let (mut rig, id) = ready_unbound_codex().await;
    rig.script(&[
        codex_frame(CODEX_EMPTY),
        codex_frame(CODEX_EMPTY),
        codex_frame(CODEX_STAGED),
        codex_frame(CODEX_STAGED),
    ]);
    let wakes = rig.wakes();
    let attempt = rig.spawn_deliver(id);
    let envelope = rig.committed().await;
    assert_eq!(envelope.kind, "msg.delivery_attempted");
    rig.apply(&envelope);
    rig.fold_rest();
    rig.armed_since(wakes).await;
    let scope = AttemptScope {
        harness: Harness::Codex,
        session_id: None,
        excluded_sessions: HashSet::from([SessionId::new("old")]),
        ..scope(id, envelope.seq)
    };
    // Same scope is idempotent; missing the exclusion is a different scope.
    rig.rt.evidence.arm(scope.clone()).unwrap();
    rig.rt
        .history
        .record(
            HistoryUpdate::Armed {
                scope: scope.clone(),
            },
            rig.now(),
        )
        .unwrap();
    let other = AttemptScope {
        excluded_sessions: HashSet::new(),
        ..scope
    };
    assert!(matches!(
        rig.rt.evidence.arm(other.clone()),
        Err(MessageError::Refused(_))
    ));
    assert!(matches!(
        rig.rt
            .history
            .record(HistoryUpdate::Armed { scope: other }, rig.now()),
        Err(MessageError::Conflict(_))
    ));
    rig.audited().await;
    assert!(rig.typed(id), "{:?}", rig.effects());
    let prompt = LifecycleEvent::PromptSubmit {
        prompt: Some(inbox_reference(id)),
    };
    rig.rt
        .evidence
        .observe(&SessionId::new("old"), Some("%1"), Harness::Codex, &prompt)
        .unwrap();
    assert!(rig.rt.evidence.receipt(id).unwrap().is_none());
    rig.rt
        .evidence
        .observe(&SessionId::new("new"), Some("%1"), Harness::Codex, &prompt)
        .unwrap();

    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert_eq!(rig.snapshot(id).hold, None);
}

/// Pin the defensive scope comparisons directly, without inventing a
/// concurrent lifecycle change through an already-held reservation.
#[tokio::test(start_paused = true)]
async fn armed_lazy_scope_rejects_wrong_exclusion_pane_or_harness() {
    let (rig, id) = ready_unbound_codex().await;
    let scope = AttemptScope {
        message_id: id,
        attempt_seq: 0,
        recipient: worker(),
        pane: pane(),
        harness: Harness::Codex,
        session_id: None,
        excluded_sessions: HashSet::from([SessionId::new("old")]),
    };
    let attempt = Attempt {
        rt: rig.rt.clone(),
        id,
        pane: pane(),
        progress: Arc::new(Mutex::new(Progress {
            attempt: AttemptCommit::Absent,
            number: 0,
            before: 0,
            seq: None,
            paste: NOT_STARTED,
            enter: NOT_STARTED,
            format: None,
            settled: None,
        })),
    };
    attempt.still_armed(&scope).await.unwrap();
    for (case, changed) in [
        (
            "exclusion",
            AttemptScope {
                excluded_sessions: HashSet::new(),
                ..scope.clone()
            },
        ),
        (
            "pane",
            AttemptScope {
                pane: PaneId::parse("%2").unwrap(),
                ..scope.clone()
            },
        ),
        (
            "harness",
            AttemptScope {
                harness: Harness::Pi,
                ..scope.clone()
            },
        ),
    ] {
        let error = attempt.still_armed(&changed).await.unwrap_err();
        assert!(
            matches!(error, MessageError::Conflict(_)),
            "{case}: {error:?}"
        );
    }
    assert!(rig.effects().is_empty());
    assert!(rig.snapshot(id).message.last_attempt.is_none());
}

/// Lifecycle moves the agent to another pane while the attempt waits for
/// its reservation: no attempt is made against the pane it asked for.
#[tokio::test(start_paused = true)]
async fn pane_move_while_admission_parked_reschedules() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    let parked = rig.park().await;
    let attempt = rig.spawn_deliver(id);
    rig.admission_requested(id).await;
    rig.commit(OrgCommand::Respawn {
        agent_id: worker(),
        role: atm_org::parse_role("worker", "+++\nharness='pi'\n+++\n").unwrap(),
        reason: "moved".into(),
    })
    .await;
    rig.commit(OrgCommand::PaneCreated {
        agent_id: worker(),
        pane: "%2".into(),
    })
    .await;
    parked.send(()).unwrap();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Conflict(_))),
        "{delivered:?}"
    );
    // The executor read nothing of %1 and typed nothing; the message has no
    // attempt, so the policy decides again on the new pane.
    assert_eq!(rig.pastes(), 0);
    rig.fold();
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.message.last_attempt, None);
    assert_eq!(snapshot.recipient.pane.as_deref(), Some("%2"));
}

/// Under the reservation the policy answers a wait (the editor has not been
/// empty for long enough): the executor returns with nothing attempted and
/// nothing written.
#[tokio::test(start_paused = true)]
async fn short_poll_yields_no_manufactured_failure() {
    let mut rig = Rig::attempt().await;
    let id = rig.queue_message().await;
    assert!(
        matches!(rig.step(id), DeliveryStep::Wait { .. }),
        "{:?}",
        rig.step(id)
    );
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();

    rig.deliver(id).await.unwrap();

    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!((snapshot.message.last_attempt, snapshot.hold), (None, None));
}

/// The organisation writer is gone: the recipient cannot be read, so nothing
/// is captured or typed, and the agent is not quarantined for it.
#[tokio::test(start_paused = true)]
async fn unavailable_org_causes_no_paste() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    rig.org_stop.cancel();
    guarded(rig.org.requests.closed()).await;
    assert!(rig.org.requests.is_closed());

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Organisation(_))),
        "{delivered:?}"
    );
    assert!(rig.effects().is_empty());
    assert_eq!(rig.reads(), 6);
    // A later reservation of the same agent and pane still acquires.
    let acquired = rig.rt.control.run_reserved(
        rig.reservation(),
        |_| async { Ok::<_, ReservationError>(()) },
        no_cleanup,
    );
    guarded(acquired).await.unwrap();
}

/// The session registry cannot answer. That is never "no session": no
/// attempt is committed, nothing is armed (so no lazy scope either), nothing
/// is typed.
#[tokio::test(start_paused = true)]
async fn registry_unavailable_never_arms() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let (before, armed) = (rig.org.status().unwrap(), rig.wakes());
    rig.registry_stop.cancel();
    guarded(rig.registry_tasks.take().unwrap().actor)
        .await
        .unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    assert_eq!((rig.pastes(), rig.reads(), rig.wakes()), (0, 6, armed));
}

/// Attempt 1 was armed and typed nothing. While attempt 2's commit is on its
/// way, the session's prompt with the exact reference arrives for attempt
/// 1's scope: the receipt wins, attempt 2 pastes nothing, and the message is
/// delivered.
#[tokio::test(start_paused = true)]
async fn late_receipt_after_commit_skips_paste() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    // The owner's client is on the pane when the paste is guarded.
    rig.script(&[pi(IDLE), focused()]);
    rig.deliver(id).await.unwrap();
    assert_eq!((rig.pastes(), rig.reads()), (0, 0));
    // A non-final attempt that typed nothing is failed by the executor.
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });

    rig.script(&[pi(IDLE), pi(IDLE)]);
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    rig.entered().await;
    let prompt = LifecycleEvent::PromptSubmit {
        prompt: Some(inbox_reference(id)),
    };
    (rig.rt.evidence)
        .observe(&SessionId::new("s1"), Some("%1"), Harness::Pi, &prompt)
        .unwrap();
    assert!(rig.rt.evidence.receipt(id).unwrap().is_some());
    rig.release();
    guarded(attempt).await.unwrap().unwrap();

    // The paste guard's frame was never read.
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    // Acknowledged only after Delivered was folded: evidence forgot it.
    assert!(rig.rt.evidence.snapshot(id).is_err());
}

/// Shutdown begins while the attempt waits for its reservation: it stops at
/// the check before its commit, with no attempt in the log.
#[tokio::test(start_paused = true)]
async fn cancel_before_attempt_commit_has_no_attempt() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();
    let parked = rig.park().await;
    let attempt = rig.spawn_deliver(id);
    rig.admission_requested(id).await;
    rig.rt.cancel.cancel();
    parked.send(()).unwrap();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    // It got as far as its first capture, and no further.
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    assert_eq!(rig.snapshot(id).message.last_attempt, None);
}

/// The first capture shows another agent's tag on the pane: the observation
/// is lost, and there is no attempt.
#[tokio::test(start_paused = true)]
async fn foreign_tag_before_the_attempt_is_an_observation_loss() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let foreign = with(pi(IDLE), |capture| {
        capture.inspection.local_agent_tag = Some("demo/other".into());
    });
    rig.script(&[foreign, pi(IDLE)]);
    let before = rig.org.status().unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Conflict(_))),
        "{delivered:?}"
    );
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    // What history knew about the pane is gone: the policy waits again.
    assert!(
        matches!(rig.step(id), DeliveryStep::Wait { .. }),
        "{:?}",
        rig.step(id)
    );
}

/// The first capture already refuses the paste for a reason the policy does
/// not see: no attempt is spent on it.
#[tokio::test(start_paused = true)]
async fn refused_paste_guard_before_the_commit_costs_no_attempt() {
    type Change = fn(&mut PaneCapture);
    let cases: [(&str, Change); 3] = [
        ("bracketed paste is off", |capture| {
            capture.inspection.bracketed_paste = Some(false);
        }),
        ("the window's panes are synchronized", |capture| {
            capture.inspection.synchronized = true;
        }),
        ("the pane's input is off", |capture| {
            capture.inspection.input_off = true;
        }),
    ];
    for (case, change) in cases {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        rig.script(&[with(pi(IDLE), change), pi(IDLE)]);
        let before = rig.org.status().unwrap();

        let delivered = rig.deliver(id).await;

        assert!(
            matches!(delivered, Err(MessageError::Refused(_))),
            "{case}: {delivered:?}"
        );
        guarded(rig.org.snapshot()).await.unwrap();
        assert_eq!(rig.org.status().unwrap(), before, "{case}");
        assert_eq!((rig.pastes(), rig.reads()), (0, 3), "{case}");
        assert_eq!(rig.snapshot(id).message.last_attempt, None, "{case}");
    }
}

/// The attempt is committed and its fold never comes. Nothing was typed, but
/// nothing can be recorded or held under an attempt history does not have:
/// cleanup fails, and the control actor keeps the agent out of reach.
#[tokio::test(start_paused = true)]
async fn unfolded_attempt_fails_cleanup_and_quarantines() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let attempt = rig.spawn_deliver(id);
    let envelope = rig.committed().await;
    assert_eq!(envelope.kind, "msg.delivery_attempted");

    // Work waits for the fold until its deadline, cleanup until its own.
    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    let later = rig.rt.control.run_reserved(
        rig.reservation(),
        |_| async { Ok::<_, ReservationError>(()) },
        no_cleanup,
    );
    let refused = guarded(later).await.unwrap_err();
    assert!(
        matches!(refused, ReservationError::Quarantined { .. }),
        "{refused:?}"
    );
}

/// Nothing is pinned about the pane's harness yet (a start, an adopt, the
/// pass after a daemon restart): the recipient cannot be observed. That is a
/// lost observation, not an observation of unknown facts: no attempt, and
/// the policy is back at its wait for a pane it knows nothing about.
#[tokio::test(start_paused = true)]
async fn unpinned_harness_is_a_lost_observation() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    (rig.rt.agents).record_baseline(worker(), "%1", PaneBaseline::adopted(100));
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    // Unknown facts would wait on the editor, with the readiness clock
    // running. A loss leaves the focus wait, which has no clock.
    let step = rig.step(id);
    assert!(
        matches!(
            step,
            DeliveryStep::Wait {
                reason: WaitReason::OwnerFocused,
                ..
            }
        ),
        "{step:?}"
    );
}

/// Whatever the one guarded paste answers, it is called once. Every tmux
/// call is counted: one per successful capture or guard, and two for a
/// failed capture including its diagnostic metadata read. A possible effect
/// is followed by cleanup's one token capture; a refusal by none. After the applied paste
/// tmux fails the first look at the editor, so the attempt ends there.
#[tokio::test(start_paused = true)]
async fn one_paste_guarded_call_per_deliver() {
    let foreign = with(pi(IDLE), |capture| {
        capture.inspection.local_agent_tag = Some("demo/other".into());
    });
    let cases = [
        // (the frames after the first capture, pastes, tmux calls, held)
        // The guard allows, the paste lands, cleanup looks for the token.
        ("applied", vec![pi(IDLE)], 1, 1 + 1 + 1 + 2 + 2, true),
        ("the guard refused", vec![focused()], 0, 1 + 1, false),
        ("a foreign tag", vec![foreign], 0, 1 + 1, false),
        // tmux fails the guard's own capture: the actor reports that like a
        // failed send, so the outcome is unknown. Cleanup's capture fails too.
        ("tmux failed", vec![], 0, 1 + 2 + 2, true),
    ];
    for (case, frames, pastes, calls, held) in cases {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        rig.script(&[pi(IDLE)]);
        rig.script(&frames);
        let before = rig.org.status().unwrap();
        let reads = rig.tmux.mock().calls().len();

        let delivered = rig.deliver(id).await;

        assert_eq!(delivered.is_ok(), !held, "{case}: {delivered:?}");
        assert_eq!((rig.pastes(), rig.keys()), (pastes, 0), "{case}");
        assert_eq!(rig.tmux.mock().calls().len() - reads, calls, "{case}");
        assert_eq!(rig.reads(), 0, "{case}");
        let snapshot = rig.snapshot(id);
        assert_eq!(snapshot.last_attempt_seq, Some(before + 1), "{case}");
        // Only an attempt that typed nothing is failed; a paste that was or
        // may have been applied is held, and nothing is written for it.
        assert_eq!(
            snapshot.hold,
            held.then_some(ExecutorHold::InputOutcomeUnknown),
            "{case}"
        );
        let status = if held {
            DeliveryStatus::Delivering
        } else {
            DeliveryStatus::Queued
        };
        assert_eq!(snapshot.message.status, status, "{case}");
        guarded(rig.org.snapshot()).await.unwrap();
        let written = rig.org.status().unwrap() - before;
        assert_eq!(written, if held { 1 } else { 2 }, "{case}");
    }
}

/// The attempt's reply is lost while its append is still on its way. Cleanup
/// asks the writer again, behind the append: the attempt exists, typed
/// nothing, and is failed for a retry.
#[tokio::test(start_paused = true)]
async fn attempt_reply_lost_fifo_snapshot_accounts_commit() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    // The writer's reply deadline passes; cleanup's snapshot then queues
    // behind the held append.
    tokio::time::advance(Duration::from_secs(7)).await;
    until("cleanup asked the writer", || {
        rig.org.requests.capacity() < rig.org.requests.max_capacity()
    })
    .await;
    assert_eq!(rig.org.status().unwrap(), before);
    rig.release();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Organisation(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
}

fn one_attempt() -> DeliveryPolicy {
    DeliveryPolicy::new(DeliverySettings {
        retry_delays: vec![],
        ..DeliverySettings::default()
    })
    .unwrap()
}

/// The final attempt types nothing. The executor records that and writes no
/// failure: the policy fails the message after the confirmation window.
#[tokio::test(start_paused = true)]
async fn final_no_effect_attempt_is_left_to_the_policy() {
    let mut rig = Rig::start(Fold::Service, true, one_attempt(), None).await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), focused()]);
    let before = rig.org.status().unwrap();

    rig.deliver(id).await.unwrap();

    // The attempt is the last event: no failure, and no hold in its place.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!((snapshot.hold, rig.pastes()), (None, 0));
    assert!(
        matches!(rig.step(id), DeliveryStep::AwaitConfirmation { .. }),
        "{:?}",
        rig.step(id)
    );
    tokio::time::advance(Duration::from_secs(3)).await;
    let failed = DeliveryStep::Fail {
        reason: FailureReason::ConfirmationTimeout,
    };
    assert_eq!(rig.step(id), failed);
}

/// Even a final no-effect attempt needs a retained NotStarted record
/// before it can be left to policy. Exercise the failure-settlement seam
/// with the real unavailable-history backend: neither the record nor a
/// fallback hold can be retained, so cleanup must fail, not report success.
#[tokio::test(start_paused = true)]
async fn final_no_effect_attempt_is_not_left_to_policy_without_history_record() {
    let mut rig = Rig::start(Fold::Hand, true, one_attempt(), None).await;
    let id = rig.ready_message().await;
    let seq = rig
        .commit(OrgCommand::DeliveryAttempted {
            message_id: id,
            attempt: 1,
            pane: pane().to_string(),
        })
        .await;
    rig.fold();
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(seq));
    let progress = Progress {
        attempt: AttemptCommit::Committed,
        number: 1,
        before: seq - 1,
        seq: Some(seq),
        paste: NOT_STARTED,
        enter: NOT_STARTED,
        format: Some(CaptureFormat::Ansi),
        settled: None,
    };
    let mut rt = rig.rt.clone();
    rt.history = MessageHistoryHandle::disabled("history is unavailable");
    let attempt = Attempt {
        rt,
        id,
        pane: pane(),
        progress: Arc::new(Mutex::new(progress)),
    };

    let settled = attempt
        .fail(progress, Instant::now() + ATTEMPT_CLEANUP_BUDGET)
        .await;

    assert_eq!(settled, Settled::Neither);
    assert!(!cleanup_succeeds(AttemptDisposition::Fail, settled));
    assert!(rig.effects().is_empty());
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(
        rig.org.status().unwrap(),
        seq,
        "no failure may be written without the record"
    );
}

/// The same final attempt under the service's own recipient job: the policy
/// fails the message once, and the owner is told once.
#[tokio::test(start_paused = true)]
async fn final_no_effect_attempt_ends_failed_with_one_owner_notice() {
    let effects = Effects {
        deliver: Arc::new(|rt, id, deadline| Box::pin(deliver(rt, id, deadline))),
        observe: Arc::new(|_, _| {
            Box::pin(async { Ok((idle_observation(), None, None, None, false)) })
        }),
        retract: no_retract(),
    };
    let mut rig = Rig::start(Fold::Service, true, one_attempt(), Some(effects)).await;
    while rig.committed.try_recv().is_ok() {}
    rig.script(&[pi(IDLE), focused()]);
    let id = MessageId::new(rig.commit(Rig::message(worker())).await);

    let mut events = Vec::new();
    for _ in 0..4 {
        events.push(rig.message_event().await);
    }

    assert!(
        matches!(&events[0], OrgEvent::MessageSent(sent) if sent.to == Address::Agent(worker()))
    );
    assert!(
        matches!(&events[1], OrgEvent::MessageDeliveryAttempted { message_id, attempt: 1, .. } if *message_id == id),
        "{events:?}"
    );
    assert!(
        matches!(&events[2], OrgEvent::MessageDeliveryFailed { message_id, final_failure: true, .. } if *message_id == id),
        "{events:?}"
    );
    assert!(
        matches!(&events[3], OrgEvent::MessageSent(notice) if notice.to == Address::Owner && notice.body.contains("failed")),
        "{events:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 0));
    // Nothing else was written for the message: one failure, one notice.
    guarded(rig.org.snapshot()).await.unwrap();
    assert!(rig.committed.try_recv().is_err());
}

/// The same final attempt when its work ends with an error: the reply to
/// its commit is lost, so nothing is armed and nothing typed. Cleanup finds
/// the attempt, records that it typed nothing and leaves it to the policy,
/// and the executor reports no error for it. The scheduler would hold a
/// committed attempt that came back with an error as "input outcome is
/// unknown", for the owner to give up. Instead the message ends failed,
/// with one notice, as when work returned normally.
#[tokio::test(start_paused = true)]
async fn final_no_effect_attempt_with_a_work_error_ends_failed() {
    let effects = Effects {
        deliver: Arc::new(|rt, id, deadline| Box::pin(deliver(rt, id, deadline))),
        observe: Arc::new(|_, _| {
            Box::pin(async { Ok((idle_observation(), None, None, None, false)) })
        }),
        retract: no_retract(),
    };
    let mut rig = Rig::start(Fold::Service, true, one_attempt(), Some(effects)).await;
    while rig.committed.try_recv().is_ok() {}
    rig.script(&[pi(IDLE), focused()]);
    let id = MessageId::new(rig.commit(Rig::message(worker())).await);
    let before = rig.org.status().unwrap();
    rig.hold();
    assert_eq!(rig.entered().await, before + 1);
    // The writer's reply deadline passes; cleanup's snapshot then queues
    // behind the held append.
    tokio::time::advance(Duration::from_secs(7)).await;
    until("cleanup asked the writer", || {
        rig.org.requests.capacity() < rig.org.requests.max_capacity()
    })
    .await;
    rig.release();

    let mut events = Vec::new();
    for _ in 0..4 {
        events.push(rig.message_event().await);
    }

    assert!(
        matches!(&events[0], OrgEvent::MessageSent(sent) if sent.to == Address::Agent(worker()))
    );
    assert!(
        matches!(&events[1], OrgEvent::MessageDeliveryAttempted { message_id, attempt: 1, .. } if *message_id == id),
        "{events:?}"
    );
    assert!(
        matches!(&events[2], OrgEvent::MessageDeliveryFailed { message_id, final_failure: true, .. } if *message_id == id),
        "{events:?}"
    );
    assert!(
        matches!(&events[3], OrgEvent::MessageSent(notice) if notice.to == Address::Owner && notice.body.contains("failed")),
        "{events:?}"
    );
    // The paste guard's frame was never read, and nothing is held.
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    assert_eq!(rig.snapshot(id).hold, None);
    guarded(rig.org.snapshot()).await.unwrap();
    assert!(rig.committed.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// After the paste: the staged draft, the one Enter, the receipt
// ---------------------------------------------------------------------------
//
// The frames go on in order: each look at the editor between the paste and
// the Enter, the Enter guard's own capture, and cleanup's token capture when
// no receipt came. The control actor paces captures of one pane, so on the
// paused clock every one of them is a timer the test lets run by waiting for
// what follows it: an audit record, or the attempt's return.

/// The whole attempt: paste, the draft read as staged, one Enter, and the
/// session's own prompt event with the exact reference. Delivered is
/// written and folded before evidence forgets the receipt, and the Enter is
/// audited once, with nothing of the message's body.
#[tokio::test(start_paused = true)]
async fn exact_receipt_delivered_after_fold() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let before = rig.org.status().unwrap();
    let unpasted = rig.snapshot(id).live.last_paste_at;
    let attempt = rig.spawn_deliver(id);

    let audit = rig.audited().await;
    // Work recorded its applied paste: the pane's paste time moved.
    assert!(rig.snapshot(id).live.last_paste_at > unpasted);
    assert_eq!(
        audit.body,
        serde_json::json!({"pane": "%1", "action": {
            "method": "msg.deliver", "message": id.to_string(), "attempt": 1,
            "op": "enter", "outcome": "ok", "error": null,
        }})
    );
    // The Enter is out and nothing confirms it yet: the attempt waits.
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);
    rig.prompt("s1", inbox_reference(id));
    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
    assert_eq!(snapshot.hold, None);
    // Acknowledged only after Delivered was folded: evidence forgot it.
    assert!(rig.rt.evidence.snapshot(id).is_err());
    // The attempt, the audit and the delivery: nothing else was written.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 3);
}

/// The harness draws the paste late: the first look still shows an empty
/// editor. That is not a mismatch. The second look shows the draft, and
/// exactly one Enter follows. With no receipt the attempt is then held at
/// the end of the confirmation window, never failed.
#[tokio::test(start_paused = true)]
async fn draft_appears_on_second_frame_then_one_enter() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    // Cleanup's capture: the submitted prompt, as the transcript's first row.
    rig.script(&[showing(&inbox_reference(id))]);
    let before = rig.org.status().unwrap();

    rig.deliver(id).await.unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::TokenVisible));
    assert_no_recovery(&rig, id);
    // The attempt and the Enter's audit: no failure was written.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 2);
}

/// The receipt wait ends at the event's deadline, not a fresh window from
/// Enter or from the fold. Cleanup's capture is already unpaced at that
/// instant, so the return itself pins the bound on the paused clock.
async fn unconfirmed_enter_returns_at_event_deadline(delay_fold: bool) {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let attempt = rig.spawn_deliver(id);
    let envelope = rig.committed().await;
    assert_eq!(envelope.kind, "msg.delivery_attempted");
    let event_at = rig.rt.clock.deadline(envelope.ts).unwrap();
    let deadline = event_at + rig.rt.policy.settings().confirmation_timeout;
    if delay_fold {
        // Work is parked on this event's fold, not on real I/O.
        tokio::time::advance(Duration::from_secs(1)).await;
    }
    rig.apply(&envelope);
    rig.fold_rest();

    guarded(attempt).await.unwrap().unwrap();

    assert_eq!(Instant::now(), deadline);
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    assert_eq!(rig.snapshot(id).hold, Some(ExecutorHold::TokenVisible));
}

#[tokio::test(start_paused = true)]
async fn unconfirmed_enter_has_no_new_confirmation_window() {
    unconfirmed_enter_returns_at_event_deadline(false).await;
}

#[tokio::test(start_paused = true)]
async fn delayed_attempt_fold_does_not_restart_confirmation_window() {
    unconfirmed_enter_returns_at_event_deadline(true).await;
}

/// The draft never shows. The executor keeps looking, sends no key, and at
/// the end of the confirmation window the attempt is held.
#[tokio::test(start_paused = true)]
async fn draft_never_appears_holds_without_enter() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    // More frames than the window has room for.
    let frames = 40;
    rig.script(&vec![pi(IDLE); frames]);
    let before = rig.org.status().unwrap();

    rig.deliver(id).await.unwrap();

    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
    // It looked more than once after the paste, and stopped.
    let looks = frames - rig.reads() / 3 - 2;
    assert!(looks > 2 && rig.reads() > 0, "{looks} looks");
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    assert_eq!(
        rig.rt.history.recovery_candidate(id, rig.now()).unwrap(),
        Some(scope(id, snapshot.last_attempt_seq.unwrap()))
    );
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

/// The Enter guard refuses on its own capture (the owner's client came to
/// the pane): nothing was sent, so the executor looks again, and the one
/// Enter goes out on a later capture that allows it.
#[tokio::test(start_paused = true)]
async fn enter_screen_changed_reobserves_before_retry() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let watched = with(staged(id), |capture| capture.focused = Some(true));
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), watched]);
    rig.script(&[staged(id), staged(id)]);
    let attempt = rig.spawn_deliver(id);

    let audit = rig.audited().await;
    assert_eq!(audit.body["action"]["outcome"], "ok");
    rig.prompt("s1", inbox_reference(id));
    guarded(attempt).await.unwrap().unwrap();

    // Six captures, two of them Enter guards, and one Enter.
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    // One audit: the refused guard sent nothing and is not an input.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert!(rig
        .committed
        .try_recv()
        .is_ok_and(|e| e.kind == "msg.delivered"));
    assert!(rig.committed.try_recv().is_err());
}

/// Any return of the Enter call but a refused screen check ends the keys of
/// the attempt, also one that says nothing was sent: more staged frames are
/// scripted and none of them gets a key.
#[tokio::test(start_paused = true)]
async fn enter_unknown_outcome_sends_no_second_key() {
    type Refusal = fn(&ReservationError) -> bool;
    let cases: [(&str, bool, Refusal); 2] = [
        // tmux fails the guard's own capture: the actor reports that like a
        // failed send. Nothing can be read after it either.
        ("tmux failed", false, |error| {
            matches!(error, ReservationError::Control(_))
        }),
        // Another agent's tag: a definite "nothing was sent".
        ("a foreign tag", true, |error| {
            matches!(error, ReservationError::TagMismatch { .. })
        }),
    ];
    for (case, readable, expected) in cases {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        rig.script(&[pi(IDLE), pi(IDLE), staged(id)]);
        if readable {
            let foreign = with(staged(id), |capture| {
                capture.inspection.local_agent_tag = Some("demo/other".into());
            });
            // The guard's frame, cleanup's, and three nobody may read.
            rig.script(&[foreign, staged(id), staged(id), staged(id), staged(id)]);
        }
        let before = rig.org.status().unwrap();
        let calls = rig.tmux.mock().calls().len();

        let delivered = rig.deliver(id).await;

        assert!(
            matches!(&delivered, Err(MessageError::Reservation(error)) if expected(error)),
            "{case}: {delivered:?}"
        );
        assert_eq!((rig.pastes(), rig.keys()), (1, 0), "{case}");
        if readable {
            assert_eq!(rig.reads(), 3 * 3, "{case}");
        } else {
            // Three one-call captures and the paste, then a failed compound
            // call plus diagnostic each for the Enter guard and cleanup.
            let made = rig.tmux.mock().calls().len() - calls;
            assert_eq!(made, 3 + 1 + 2 + 2, "{case}");
        }
        let hold = if readable {
            ExecutorHold::EnterNotSent
        } else {
            ExecutorHold::InputOutcomeUnknown
        };
        assert_eq!(rig.snapshot(id).hold, Some(hold), "{case}");
        // The returned call is audited once, as an error; nothing is failed.
        let audit = rig.audited().await;
        assert_eq!(audit.body["action"]["outcome"], "error", "{case}");
        rig.rt.control.flush_audits().await;
        guarded(rig.org.snapshot()).await.unwrap();
        assert_eq!(rig.org.status().unwrap(), before + 2, "{case}");
    }
}

/// Copy mode is a no-effect error, but unlike ScreenChanged it must end
/// the attempt immediately. Only cleanup may read another frame; even an
/// exact staged draft after the refusal must not lead to another Enter.
#[tokio::test(start_paused = true)]
async fn enter_pane_input_refusal_ends_attempt_without_another_look() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let mode = with(staged(id), |capture| capture.inspection.in_mode = true);
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), mode]);
    // One cleanup frame, then three frames nobody may read.
    rig.script(&vec![staged(id); 4]);

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(
                ReservationError::PaneInputRefused { .. }
            ))
        ),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 3 * 3));
    assert_eq!(rig.snapshot(id).hold, Some(ExecutorHold::EnterNotSent));
}

/// The wait for the receipt wakes on evidence's own change counter and reads
/// what evidence retained. A change that is no receipt (the session is
/// active) keeps it waiting; the exact prompt then ends it.
#[tokio::test(start_paused = true)]
async fn confirmation_watch_wake_rechecks_retained_receipt() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let attempt = rig.spawn_deliver(id);
    rig.audited().await;

    let wakes = rig.wakes();
    rig.prompt("s1", "something else the session was told".into());
    assert_ne!(rig.wakes(), wakes, "activity did not change evidence");
    assert!(rig.rt.evidence.snapshot(id).unwrap().probably_landed);
    // The clock stands still: whatever the wake led to has happened now.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert!(!attempt.is_finished());
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);

    let receipt_at = Instant::now();
    rig.prompt("s1", inbox_reference(id));
    // Still no time passes: the wake ends the wait, not the window's end.
    guarded(attempt).await.unwrap().unwrap();
    assert_eq!(
        Instant::now(),
        receipt_at,
        "receipt completion used the timer"
    );
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert!(rig.typed(id), "{:?}", rig.effects());
}

/// The session reports the exact reference after the paste and before the
/// Enter (the owner submitted the draft, or an earlier attempt's prompt came
/// late): the message is delivered, and a second prompt is not sent.
#[tokio::test(start_paused = true)]
async fn receipt_before_enter_sends_no_key() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    // The look that would allow the Enter; its guard has no frame.
    rig.script(&[pi(IDLE), pi(IDLE), staged(id)]);
    rig.tmux_gate.hold_next(Effect::PasteText).unwrap();
    let attempt = rig.spawn_deliver(id);
    guarded(rig.tmux_gate.entered()).await;
    rig.prompt("s1", inbox_reference(id));
    rig.tmux_gate.release();

    guarded(attempt).await.unwrap().unwrap();

    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 0));
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert!(rig.rt.evidence.snapshot(id).is_err());
    assert_no_recovery(&rig, id);
}

/// The registry row of a new session on the worker's pane.
fn row(session: &str) -> SessionDomain {
    let mut row = SessionDomain::new(
        SessionId::new(session),
        AgentType::GeneralPurpose,
        Model::default(),
    );
    row.harness = Harness::Pi;
    row.tmux_pane = Some(pane().to_string());
    row
}

/// While the attempt's event is on its way, the session the agent is bound
/// to ends and another one starts on the pane. The attempt was committed
/// for the first one: nothing is pasted, and it is failed for a retry.
#[tokio::test(start_paused = true)]
async fn session_changed_before_paste_no_input() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    // The first capture alone. A paste guard would find no frame, which
    // leaves an unknown outcome and a hold. (No spare frame is scripted and
    // counted instead: the agent service looks at the pane after a registry
    // change, once the attempt has released it.)
    rig.script(&[pi(IDLE)]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    let registry = rig.rt.registry.clone();
    guarded(registry.remove(SessionId::new("s1")))
        .await
        .unwrap();
    guarded(registry.register(row("s2"))).await.unwrap();
    rig.release();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
}

/// A row can arrive while delivery is waiting for its reservation. The
/// binding observer is behind that reservation, so a Ready unbound Codex
/// recipient with an eligible row is reachable and must spend no attempt.
#[tokio::test(start_paused = true)]
async fn unbound_codex_with_an_eligible_row_is_refused_before_commit() {
    let (mut rig, id) = ready_unbound_codex().await;
    rig.fold_rest();
    let parked = rig.park().await;
    let attempt = rig.spawn_deliver(id);
    rig.admission_requested(id).await;
    let mut row = row("new");
    row.harness = Harness::Codex;
    rig.rt.registry.register(row).await.unwrap();
    let recipient = rig.rt.agents.recipient(&worker()).await.unwrap();
    assert_eq!(recipient.status, AgentStatus::Ready);
    assert!(recipient.session_id.is_none());
    assert_eq!(
        recipient.session.as_ref().map(|row| row.id.clone()),
        Some(SessionId::new("new"))
    );
    // The scheduler's observer may already know this row and see a stable
    // empty editor without binding it. Keep policy ready so that skipping
    // the executor's gate really spends an attempt, rather than just
    // returning a policy wait for a newly observed source.
    let observed = HistoryUpdate::Observed {
        recipient: worker(),
        observation: observation(&recipient, &codex_frame(CODEX_EMPTY), None).unwrap(),
    };
    rig.rt.history.record(observed, rig.now()).unwrap();
    tokio::time::advance(rig.rt.policy.settings().stable_idle).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 1 });
    rig.script(&[codex_frame(CODEX_EMPTY)]);
    parked.send(()).unwrap();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert!(rig.snapshot(id).message.last_attempt.is_none());
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
}

/// s3-d1: since a daemon restart the worker's pane shows only the discovery
/// row of the process its recorded session runs in. `recorded`: that
/// process's `session.process`, or none. The attempt starts once the pane
/// changed under a parked reservation, so no observer pass reads its frames.
async fn restarted_seat(
    recorded: bool,
) -> (Rig, MessageId, JoinHandle<Result<(), MessageError>>, u64) {
    restarted_seat_seeing(recorded, |id| {
        vec![pi(IDLE), pi(IDLE), staged(id), staged(id)]
    })
    .await
}

/// As `restarted_seat`, with the attempt's frames for the message's id.
async fn restarted_seat_seeing(
    recorded: bool,
    frames: impl Fn(MessageId) -> Vec<PaneCapture>,
) -> (Rig, MessageId, JoinHandle<Result<(), MessageError>>, u64) {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let parked = rig.park().await;
    let attempt = rig.spawn_deliver(id);
    rig.admission_requested(id).await;
    let registry = rig.rt.registry.clone();
    guarded(registry.remove(SessionId::new("s1")))
        .await
        .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    guarded(registry.register_discovered(
        SessionId::pending_from_pid(pid),
        pid,
        cwd.path().to_path_buf(),
        Some("%1".into()),
        Harness::Pi,
    ))
    .await
    .unwrap();
    if recorded {
        let start = crate::org::message_service_tests::own_process_start();
        let seq = rig
            .commit(crate::org::message_service_tests::own_process("s1", start))
            .await;
        rig.folded(seq).await;
    }
    let before = rig.org.status().unwrap();
    rig.script(&frames(id));
    parked.send(()).unwrap();
    (rig, id, attempt, before)
}

/// s3-d1 review S1. Break: a retry on a process-matched discovery row is
/// pasted although the harness has reported nothing since the restart (with
/// hooks gone or a wrong match, nothing ever confirms it, and each retry
/// would paste again). Attempt 1 types nothing here (the owner is on the
/// pane) and is failed for its retry; attempt 2 waits with its reason: no
/// attempt is committed and nothing is typed. The wait ends when the harness
/// speaks and its row becomes the session's real row.
#[tokio::test(start_paused = true)]
async fn retry_on_a_process_matched_row_waits_for_the_harness() {
    let (rig, id, attempt, before) =
        restarted_seat_seeing(true, |_| vec![pi(IDLE), focused()]).await;
    guarded(attempt).await.unwrap().unwrap();
    assert_eq!(rig.pastes(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });
    guarded(rig.org.snapshot()).await.unwrap();
    let committed = rig.org.status().unwrap();
    // A whole attempt's frames: without the wait, attempt 2 would be typed.
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let waited = rig.deliver(id).await;
    assert!(
        matches!(&waited, Err(MessageError::Refused(text)) if text == RETRY_WAITS_FOR_HARNESS),
        "{waited:?}"
    );
    assert_eq!(rig.pastes(), 0);
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(
        rig.org.status().unwrap(),
        committed,
        "no attempt was committed"
    );
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });
    let recipient = guarded(rig.rt.agents.recipient(&worker())).await.unwrap();
    assert!(recipient.process_matched);
    // The harness speaks: its row becomes the recorded session's own row.
    guarded(rig.rt.registry.apply_lifecycle_event(
        SessionId::new("s1"),
        LifecycleEvent::WorkingEnd,
        Harness::Pi,
        Some(std::process::id()),
        Some("%1".into()),
    ))
    .await
    .unwrap();
    let recipient = guarded(rig.rt.agents.recipient(&worker())).await.unwrap();
    assert!(!recipient.process_matched && !recipient.unconfirmed);
    assert_eq!(
        recipient.session.map(|row| row.id),
        Some(SessionId::new("s1"))
    );
}

/// Break: the recipient ignores the recorded process: the gate refuses
/// before any commit and nothing is typed (the unrecorded case shows it, as
/// the worker's binding (2023) predates this process).
#[tokio::test(start_paused = true)]
async fn restarted_seat_matched_by_process_takes_a_delivery_without_a_harness_event() {
    let (rig, id, attempt, _) = restarted_seat(false).await;
    let delivered = guarded(attempt).await.unwrap();
    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert!(rig.snapshot(id).message.last_attempt.is_none());

    let (mut rig, id, attempt, before) = restarted_seat(true).await;
    rig.audited().await;
    // Typed with no harness event since the restart: the attempt is armed
    // for the recorded session, and its own prompt-submit confirms it.
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.snapshot(id).last_attempt_seq, Some(before + 1));
    rig.prompt("s1", inbox_reference(id));
    guarded(attempt).await.unwrap().unwrap();
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
    let state = guarded(rig.org.snapshot()).await.unwrap();
    let receipt = state.message(&id).unwrap().receipt.clone().unwrap();
    assert_eq!(receipt.session_id.as_str(), "s1");
    assert_eq!(receipt.confirmation, "prompt_submit_exact_reference");
}

/// Known limit (F1): the matched process runs another session by now (a
/// hand `/clear` while atmd was down). Its prompt-submit names the message
/// but is not the attempted session: the message is held as probably
/// landed, never confirmed for the other session and never typed again.
#[tokio::test(start_paused = true)]
async fn matched_seat_prompt_from_another_session_holds_the_message() {
    let (mut rig, id, attempt, _) = restarted_seat(true).await;
    rig.audited().await;
    assert!(rig.typed(id), "{:?}", rig.effects());
    rig.prompt("s9", inbox_reference(id));
    let evidence = rig.rt.evidence.snapshot(id).unwrap();
    assert!(evidence.probably_landed);
    assert!(evidence.receipt.is_none());
    let _ = guarded(attempt).await.unwrap();
    assert!(rig.typed(id), "typed once: {:?}", rig.effects());
    let snapshot = rig.snapshot(id);
    assert_ne!(snapshot.message.status, DeliveryStatus::Delivered);
    assert!(snapshot.message.receipt.is_none());
}

/// The same arrival race for a bound agent: another session's row does not
/// match its recorded binding even at the first capture, before any commit.
#[tokio::test(start_paused = true)]
async fn bound_recipient_with_another_row_is_refused_before_commit() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    let parked = rig.park().await;
    let attempt = rig.spawn_deliver(id);
    rig.admission_requested(id).await;
    rig.rt.registry.remove(SessionId::new("s1")).await.unwrap();
    rig.rt.registry.register(row("s2")).await.unwrap();
    rig.script(&[pi(IDLE)]);
    parked.send(()).unwrap();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Refused(_))),
        "{delivered:?}"
    );
    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert!(rig.snapshot(id).message.last_attempt.is_none());
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
}

/// A change after the paste, before the draft is seen: the reference is
/// staged in a pane whose session is no longer the armed one. No Enter; the
/// attempt is held, with the token as the reason. Two changes: the pane's
/// row is another session's while the agent is still bound to the first
/// (the gate refuses), and the agent is bound to the new session as well
/// (the gate agrees with itself, and its answer is not the armed scope's).
#[tokio::test(start_paused = true)]
async fn session_changed_before_enter_no_key() {
    for rebound in [false, true] {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        // The look that would allow the Enter, and cleanup's capture. The
        // Enter guard's own frame is not scripted: reaching it would fail
        // the read count as well as the key count.
        rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
        let before = rig.org.status().unwrap();
        let attempt = rig.spawn_deliver(id);
        rig.pasted().await;
        let registry = rig.rt.registry.clone();
        guarded(registry.remove(SessionId::new("s1")))
            .await
            .unwrap();
        guarded(registry.register(row("s2"))).await.unwrap();
        if rebound {
            rig.commit(OrgCommand::SessionBound {
                agent_id: worker(),
                session_id: SessionId::new("s2"),
            })
            .await;
        }

        let delivered = guarded(attempt).await.unwrap();

        assert_eq!(
            matches!(delivered, Err(MessageError::Conflict(_))),
            rebound,
            "{delivered:?}"
        );
        assert_eq!(
            matches!(delivered, Err(MessageError::Refused(_))),
            !rebound,
            "{delivered:?}"
        );
        assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 0));
        let snapshot = rig.snapshot(id);
        assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
        assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
        // No failure, and no Enter to audit: the attempt, and the binding.
        rig.rt.control.flush_audits().await;
        guarded(rig.org.snapshot()).await.unwrap();
        let written = rig.org.status().unwrap() - before;
        assert_eq!(written, 1 + u64::from(rebound));
    }
}

// ---------------------------------------------------------------------------
// The guard on real frames
// ---------------------------------------------------------------------------

const CLAUDE_IDLE_COMPACTED: &str = include_str!(
    "../../../atm-claude-adapter/tests/fixtures/claude_idle_compacted_2.1.332_130.styled.txt"
);

fn idle_compacted_claude_draft(draft: &str) -> String {
    // Synthetic: insert an unsent draft in the captured editor, leaving its cursor after the text.
    body(CLAUDE_IDLE_COMPACTED).replacen("❯\u{a0}\x1b[7m ", &format!("❯\u{a0}{draft}\x1b[7m "), 1)
}

fn idle_compacted_claude_guard(
    input: GuardedInput,
    frame: &str,
    reference: &str,
) -> DeliveryGuardFacts {
    use crate::org::agent_screen_tests::{capture, ROOT};
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = PaneBaseline::adopted(ROOT)
        .with_harness("claude".into())
        .unwrap();
    let frame =
        capture(frame, CaptureFormat::Ansi, Some(ROOT), Some("claude")).with_focus(Some(false));
    guard_facts(input, &frame, screen, &baseline, reference)
}

#[test]
fn idle_compacted_claude_allows_paste_into_empty_editor() {
    let reference = inbox_reference(MessageId::new(123));
    let facts = idle_compacted_claude_guard(GuardedInput::Paste, CLAUDE_IDLE_COMPACTED, &reference);
    assert!(guard_allows_input(&facts), "{facts:?}");
}

#[test]
fn idle_compacted_claude_allows_enter_for_exact_staged_reference() {
    let reference = inbox_reference(MessageId::new(123));
    let staged = idle_compacted_claude_draft(&reference);
    let facts = idle_compacted_claude_guard(GuardedInput::Enter, &staged, &reference);
    assert!(guard_allows_input(&facts), "{facts:?}");
}

#[test]
fn idle_compacted_claude_refuses_foreign_draft_busy_and_unknown() {
    let reference = inbox_reference(MessageId::new(123));
    let foreign = idle_compacted_claude_draft("my unsent draft");
    for action in [GuardedInput::Paste, GuardedInput::Enter] {
        let facts = idle_compacted_claude_guard(action, &foreign, &reference);
        assert_eq!(facts.screen.input, InputState::Draft);
        assert_eq!(facts.staged, Some(false));
        assert!(!guard_allows_input(&facts), "foreign draft: {facts:?}");
    }

    let staged = idle_compacted_claude_draft(&reference);
    for (editor, frame) in [
        ("empty", body(CLAUDE_IDLE_COMPACTED)),
        ("exact staged", staged.as_str()),
        ("foreign draft", foreign.as_str()),
    ] {
        // Synthetic: change only the footer or the notice in the captured layout.
        let busy = frame.replacen(" · ← for agents", " · esc to interrupt · ← for agents", 1);
        let unknown = frame.replacen("Compacted while idle,", "Compacted while away,", 1);
        for (state, frame) in [("busy footer", busy), ("unknown transcript", unknown)] {
            for action in [GuardedInput::Paste, GuardedInput::Enter] {
                let facts = idle_compacted_claude_guard(action, &frame, &reference);
                assert_eq!(facts.screen.turn, TurnState::Unknown, "{editor}, {state}");
                assert!(!guard_allows_input(&facts), "{editor}, {state}: {facts:?}");
            }
        }
    }
}

/// `guard_facts` reads one capture once: the control read's facts and its
/// dialog, the staged match and the pane's flags. With pi in the foreground
/// the real idle frame allows a paste; with the shell there every screen
/// fact is unknown, the control dialog included, and nothing is allowed.
#[test]
fn foreground_unknown_masks_editor_facts() {
    let screen = agent_screen(Harness::Pi).unwrap();
    let reference = inbox_reference(MessageId::new(123));
    let idle = pi(IDLE);
    let facts = guard_facts(GuardedInput::Paste, &idle, screen, &baseline(), &reference);
    assert_eq!(facts.control_dialog, ControlDialog::None);
    assert_eq!(facts.screen, screen.control(&idle, &baseline()).facts);
    assert!(guard_allows_input(&facts), "{facts:?}");

    let shell = with(pi(IDLE), |capture| {
        capture.inspection.foreground_command = Some("zsh".into());
    });
    for input in [GuardedInput::Paste, GuardedInput::Enter] {
        let facts = guard_facts(input, &shell, screen, &baseline(), &reference);
        assert_eq!(facts.screen, ScreenFacts::default());
        assert_eq!(facts.control_dialog, ControlDialog::Unknown);
        assert_eq!(facts.staged, None);
        assert!(!guard_allows_input(&facts), "{facts:?}");
    }
}

/// Exercise the guard's redundant flag wiring directly: the actor normally
/// refuses these frames before invoking the delivery predicate.
#[test]
fn guard_capture_flags_refuse_enter_before_actor_checks() {
    let id = MessageId::new(123);
    let reference = inbox_reference(id);
    let screen = agent_screen(Harness::Pi).unwrap();
    let good = guard_facts(
        GuardedInput::Enter,
        &staged(id),
        screen,
        &baseline(),
        &reference,
    );
    assert!(guard_allows_input(&good));
    for (in_mode, synchronized) in [(true, false), (false, true)] {
        // Synthetic: change only the mode/synchronization flags of the staged frame.
        let frame = with(staged(id), |capture| {
            capture.inspection.in_mode = in_mode;
            capture.inspection.synchronized = synchronized;
        });
        let facts = guard_facts(GuardedInput::Enter, &frame, screen, &baseline(), &reference);
        assert_eq!(facts.in_mode, in_mode);
        assert_eq!(facts.synchronized, synchronized);
        assert!(!guard_allows_input(&facts), "{facts:?}");
    }
}

/// Real command-completion frames (Codex 0.167.0 with `/new` typed, Claude
/// 2.1.325 with `/clear` typed; each adapter's fixture README has the
/// `Captured:` line): the adapter matches the draft exactly, a popup is
/// open, and the guard gives no Enter. A match never picks a popup's row.
#[test]
fn completion_frames_refuse_enter_despite_an_exact_draft() {
    use crate::org::agent_screen_tests::capture as shot_of;
    let frames = [
        (
            Harness::Codex,
            "codex",
            "/new",
            include_str!(
                "../../../atm-codex-adapter/tests/fixtures/screen_styled_p1_b09-valid-new-draft-100x32_0.167.0.txt"
            ),
        ),
        (
            Harness::ClaudeCode,
            "claude",
            "/clear",
            include_str!(
                "../../../atm-claude-adapter/tests/fixtures/screen_styled_p1_B-clear-001-120x40_2.1.325.txt"
            ),
        ),
    ];
    for (harness, command, draft, fixture) in frames {
        let screen = agent_screen(harness).unwrap();
        let baseline = (PaneBaseline::adopted(100).with_harness(command.into())).unwrap();
        let capture =
            shot_of(fixture, CaptureFormat::Ansi, Some(100), Some(command)).with_focus(Some(false));
        let facts = guard_facts(GuardedInput::Enter, &capture, screen, &baseline, draft);
        assert_eq!(facts.staged, Some(true), "{command}: {facts:?}");
        assert!(!guard_allows_input(&facts), "{command}: {facts:?}");

        // Synthetic: delivery guard adversarial mutation of a captured
        // command-completion frame: the reference in place of the command.
        let reference = inbox_reference(MessageId::new(123));
        let mutated = with(capture, |capture| {
            capture.text = capture.text.replace(draft, &reference);
        });
        let facts = guard_facts(GuardedInput::Enter, &mutated, screen, &baseline, &reference);
        assert!(!guard_allows_input(&facts), "{command}: {facts:?}");
    }
}

// ---------------------------------------------------------------------------
// Settlement: effects whose return is held or lost, cancellation, lost replies
// ---------------------------------------------------------------------------

/// The paste is in tmux and its call has not returned when the work deadline
/// passes. The attempt marked it unknown before the call, so cleanup holds
/// and writes no failure; it also records the paste, which work no longer
/// could: the pane's paste time is set.
#[tokio::test(start_paused = true)]
async fn timeout_after_uncertain_paste_holds() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();
    rig.tmux_gate.hold_next(Effect::PasteText).unwrap();
    // A work deadline that passes while the paste's return is held.
    let deadline = Instant::now() + Duration::from_secs(1);
    let attempt = tokio::spawn(deliver(rig.rt.clone(), id, deadline));
    guarded(rig.tmux_gate.entered()).await;
    assert_eq!(rig.pastes(), 1);
    // Work is inside the paste call and has recorded nothing about it.
    let recorded = rig.snapshot(id).live.last_paste_at;

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    assert!(snapshot.live.last_paste_at > recorded);
    assert_no_recovery(&rig, id);
    rig.tmux_gate.release();
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
}

/// tmux took the paste and then reported a failure: the outcome is unknown.
/// Held, no failure, and no second paste.
#[tokio::test(start_paused = true)]
async fn paste_sent_then_failed_holds() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id)]);
    let before = rig.org.status().unwrap();
    rig.tmux_gate
        .fail_next_after_effect(Effect::PasteText)
        .unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Control(_)))
        ),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 0));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
    assert_no_recovery(&rig, id);
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

/// The Enter is in tmux and its call has not returned when the work deadline
/// passes: held, no failure, no second key.
#[tokio::test(start_paused = true)]
async fn timeout_after_enter_holds() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let before = rig.org.status().unwrap();
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let attempt = tokio::spawn(deliver(rig.rt.clone(), id, deadline));
    guarded(rig.tmux_gate.entered()).await;
    assert!(rig.typed(id), "{:?}", rig.effects());

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    assert_no_recovery(&rig, id);
    rig.tmux_gate.release();
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
    assert!(rig.typed(id), "{:?}", rig.effects());
}

/// The supervisor stops work inside Enter. A visible cleanup token cannot
/// turn its unknown result into the claim that no Enter was sent.
#[tokio::test(start_paused = true)]
async fn held_enter_with_visible_cleanup_token_has_unknown_outcome() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let before = rig.org.status().unwrap();
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let attempt = tokio::spawn(deliver(rig.rt.clone(), id, deadline));
    guarded(rig.tmux_gate.entered()).await;
    assert!(rig.typed(id), "{:?}", rig.effects());

    let read_generation = rig.read_events.borrow().0;
    tokio::time::advance(Duration::from_secs(3)).await;
    rig.capture_consumed_since(read_generation).await;
    // Completion is retained, so a late waiter neither misses it nor reads again.
    rig.capture_consumed_since(read_generation).await;
    rig.tmux_gate.release();
    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    assert!(rig.typed(id), "{:?}", rig.effects());
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_no_recovery(&rig, id);
    // Work never received/classified the key's result: no returned-call audit,
    // no Delivered or DeliveryFailed, just the committed attempt.
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

/// tmux took the Enter and then reported a failure. More staged frames are
/// waiting, and no second key follows: held, audited once as an error.
#[tokio::test(start_paused = true)]
async fn enter_sent_then_failed_is_not_repeated() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    // Cleanup's frame, and two nobody may read.
    rig.script(&[staged(id), staged(id), staged(id)]);
    rig.tmux_gate
        .fail_next_after_effect(Effect::SendKeys)
        .unwrap();

    let delivered = rig.deliver(id).await;

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Control(_)))
        ),
        "{delivered:?}"
    );
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 2 * 3);
    assert_eq!(
        rig.snapshot(id).hold,
        Some(ExecutorHold::InputOutcomeUnknown)
    );
    let audit = rig.audited().await;
    assert_eq!(audit.body["action"]["outcome"], "error");
}

/// The Enter's call returns after the confirmation window has ended. That
/// is no failure and no reason for another input: the attempt is held.
#[tokio::test(start_paused = true)]
async fn deadline_already_past_at_enter_return_is_not_failure() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let before = rig.org.status().unwrap();
    rig.tmux_gate.hold_next(Effect::SendKeys).unwrap();
    let attempt = rig.spawn_deliver(id);
    guarded(rig.tmux_gate.entered()).await;
    let window = rig.rt.policy.settings().confirmation_timeout;
    tokio::time::advance(window).await;
    rig.tmux_gate.release();

    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::TokenVisible));
    // The attempt and the Enter's audit: no failure.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 2);
}

/// The reply to `Delivered` is lost while its append is on its way. The
/// receipt is acknowledged only after `Delivered` is folded, so it is still
/// retained when cleanup gives up, and the message is delivered once the
/// append lands. Nothing is typed again.
#[tokio::test(start_paused = true)]
async fn delivered_reply_lost_is_folded_before_ack() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let attempt = rig.spawn_deliver(id);
    rig.audited().await;
    rig.hold();
    rig.prompt("s1", inbox_reference(id));

    // `Delivered` is entered and held: the receipt must not be gone yet.
    let seq = rig.entered().await;
    assert!(rig.rt.evidence.receipt(id).unwrap().is_some());
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);
    // The writer's reply deadline passes, and cleanup gives up on the write.
    tokio::time::advance(Duration::from_secs(7)).await;
    guarded(attempt).await.unwrap().unwrap();
    assert!(rig.rt.evidence.receipt(id).unwrap().is_some());
    assert_eq!(rig.snapshot(id).hold, None);

    rig.release();
    rig.folded(seq).await;
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert!(rig.typed(id), "{:?}", rig.effects());
}

/// Shutdown begins after the paste and before the Enter: no Enter, and the
/// attempt is held with the token as its reason.
#[tokio::test(start_paused = true)]
async fn cancel_between_paste_and_enter_holds_without_enter() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    // The look that would allow the Enter, and cleanup's capture.
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    let before = rig.org.status().unwrap();
    rig.fold_rest();
    let attempt = rig.spawn_deliver(id);
    rig.pasted().await;
    rig.rt.cancel.cancel();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.keys(), rig.reads()), (1, 0, 0));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

/// Shutdown begins while the attempt waits for its receipt: it is held, not
/// failed. The session's prompt event arrives afterwards and still wins:
/// the hold does not stand in the way of `Delivered`.
#[tokio::test(start_paused = true)]
async fn cancel_while_awaiting_receipt_holds_and_receipt_still_wins() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    rig.fold_rest();
    let attempt = rig.spawn_deliver(id);
    rig.audited().await;
    rig.rt.cancel.cancel();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    assert!(rig.typed(id), "{:?}", rig.effects());
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::TokenVisible));

    rig.prompt("s1", inbox_reference(id));
    let receipt = rig.rt.evidence.receipt(id).unwrap().unwrap();
    let seq = rig
        .commit(OrgCommand::Delivered {
            message_id: id,
            session_id: receipt.session_id.clone(),
            confirmation: receipt.confirmation.clone(),
        })
        .await;
    rig.folded(seq).await;
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
    assert!(rig.typed(id), "{:?}", rig.effects());
}

// ---------------------------------------------------------------------------
// The reference in real editors
// ---------------------------------------------------------------------------
//
// Captured with the reference pasted and never submitted, in each harness's
// editor at three widths; each adapter's fixture README has the `Captured:`
// lines. `r0` frames hold `[m123] ...`, `r1` frames `[m123456] ...`.

macro_rules! p3 {
    ($vendor:literal, $name:literal, $version:literal) => {
        include_str!(concat!(
            "../../../atm-",
            $vendor,
            "-adapter/tests/fixtures/screen_p3_",
            $name,
            "_",
            $version,
            ".styled.txt"
        ))
    };
}

/// On every real frame of 80 and 120 columns the guard allows a paste into
/// the empty editor and an Enter on the staged reference, and neither the
/// other way round. At 28 columns the reference wraps: no adapter proves a
/// wrapped draft, so no frame there gets an Enter.
#[test]
fn real_staged_reference_frames_allow_enter_only_unwrapped() {
    use crate::org::agent_screen_tests::capture as shot_of;
    let (paste, enter) = (GuardedInput::Paste, GuardedInput::Enter);
    // (harness, its command, [(message id, the empty frame, the staged one)])
    let harnesses = [
        (
            Harness::ClaudeCode,
            "claude",
            [
                (
                    123,
                    p3!("claude", "80x40-r0-C-u-empty", "2.1.325"),
                    p3!("claude", "80x40-r0-C-u-staged", "2.1.325"),
                ),
                (
                    123_456,
                    p3!("claude", "120x40-r1-C-u-empty", "2.1.325"),
                    p3!("claude", "120x40-r1-C-u-staged", "2.1.325"),
                ),
                (
                    123_456,
                    p3!("claude", "28x40-r1-C-u-empty", "2.1.325"),
                    p3!("claude", "28x40-r1-C-u-staged", "2.1.325"),
                ),
            ],
        ),
        (
            Harness::Codex,
            "codex",
            [
                (
                    123,
                    p3!("codex", "80x40-r0-C-u-empty", "0.167.0"),
                    p3!("codex", "80x40-r0-C-u-staged", "0.167.0"),
                ),
                (
                    123_456,
                    p3!("codex", "120x40-r1-C-u-empty", "0.167.0"),
                    p3!("codex", "120x40-r1-C-u-staged", "0.167.0"),
                ),
                (
                    123_456,
                    p3!("codex", "28x40-r1-C-u-empty", "0.167.0"),
                    p3!("codex", "28x40-r1-C-u-staged", "0.167.0"),
                ),
            ],
        ),
        (
            Harness::Pi,
            "pi",
            [
                (
                    123,
                    p3!("pi", "80x40-r0-C-u-empty", "1.5.0"),
                    p3!("pi", "80x40-r0-C-u-staged", "1.5.0"),
                ),
                (
                    123_456,
                    p3!("pi", "120x40-r1-C-u-empty", "1.5.0"),
                    p3!("pi", "120x40-r1-C-u-staged", "1.5.0"),
                ),
                (
                    123_456,
                    p3!("pi", "28x40-r1-C-u-empty", "1.5.0"),
                    p3!("pi", "28x40-r1-C-u-staged", "1.5.0"),
                ),
            ],
        ),
    ];
    for (harness, command, frames) in harnesses {
        let screen = agent_screen(harness).unwrap();
        let baseline = (PaneBaseline::adopted(100).with_harness(command.into())).unwrap();
        let allows = |input, fixture: &str, reference: &str| {
            let capture = replay_pi(
                shot_of(fixture, CaptureFormat::Ansi, Some(100), Some(command)),
                harness,
            )
            .with_focus(Some(false));
            guard_allows_input(&guard_facts(input, &capture, screen, &baseline, reference))
        };
        for (wrapped, (id, empty, staged)) in [false, false, true].into_iter().zip(frames) {
            let reference = inbox_reference(MessageId::new(id));
            let case = format!("{command}, m{id}, wrapped: {wrapped}");
            assert_eq!(allows(enter, staged, &reference), !wrapped, "{case}");
            assert!(!allows(paste, staged, &reference), "{case}");
            assert!(!allows(enter, empty, &reference), "{case}");
            // Only pi's editor is read as empty at 28 columns.
            let pastes = !wrapped || harness == Harness::Pi;
            assert_eq!(allows(paste, empty, &reference), pastes, "{case}");
            // Another message's reference is not this draft.
            let other = inbox_reference(MessageId::new(id + 1));
            assert!(!allows(enter, staged, &other), "{case}");
        }
    }
}

/// A real pi frame of S1's, as %1 reports it at `width` columns.
fn p3_pi(fixture: &str, width: u16) -> PaneCapture {
    with(pi(fixture), |capture| capture.inspection.pane.width = width)
}

/// The worker on a log that makes its first message `m123456`, the id in
/// the `r1` captures: the seed is four events, the message the fifth. The
/// test's own task folds: the message service's projection starts at zero.
async fn rig_for_m123456() -> (Rig, MessageId) {
    let policy = DeliveryPolicy::default();
    let mut rig = Rig::start_at(123_451, Fold::Hand, true, policy, None).await;
    let id = rig.ready_message().await;
    assert_eq!(id, MessageId::new(123_456));
    rig.fold_rest();
    (rig, id)
}

/// The whole attempt on real pi 1.5.0 frames at 120 columns: the empty
/// editor takes the paste, the staged reference gets its one Enter, and the
/// session's prompt event delivers the message.
#[tokio::test(start_paused = true)]
async fn real_pi_reference_is_staged_submitted_and_confirmed() {
    let (mut rig, id) = rig_for_m123456().await;
    let empty = p3_pi(p3!("pi", "120x40-r1-C-u-empty", "1.5.0"), 120);
    let staged = p3_pi(p3!("pi", "120x40-r1-C-u-staged", "1.5.0"), 120);
    rig.script(&[empty.clone(), empty, staged.clone(), staged]);
    let attempt = rig.spawn_deliver(id);

    let audit = rig.audited().await;
    assert_eq!(audit.body["action"]["outcome"], "ok");
    rig.prompt("s1", inbox_reference(id));
    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivered);
}

/// Real pi 1.5.0 frames at 28 columns, where the reference wraps. The empty
/// editor is read as empty, so the reference is pasted; the wrapped draft is
/// never proven, so no Enter is sent; at the end of the confirmation window
/// the attempt is held with the token as its reason, and nothing is failed.
/// The reference stays in the editor: the executor removes no text.
#[tokio::test(start_paused = true)]
async fn narrow_reference_and_trailing_padding_ambiguity_no_enter() {
    let (rig, id) = rig_for_m123456().await;
    let empty = p3_pi(p3!("pi", "28x40-r1-C-u-empty", "1.5.0"), 28);
    let staged = p3_pi(p3!("pi", "28x40-r1-C-u-staged", "1.5.0"), 28);
    rig.script(&[empty.clone(), empty]);
    // More looks than the window has room for, and cleanup's capture.
    rig.script(&vec![staged; 40]);
    let before = rig.org.status().unwrap();

    rig.deliver(id).await.unwrap();

    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
    assert!(rig.reads() > 0 && rig.reads() < 38 * 3, "{}", rig.reads());
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
    // The attempt is the last event: no failure, so no retry.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

// ---------------------------------------------------------------------------
// Settlement against the policy: holds block, a proven no-effect retries
// ---------------------------------------------------------------------------

/// One whole attempt whose Enter is sent and never confirmed, optionally
/// with other activity in the session while it waits (a prompt event that
/// is not the reference: the hook for ours was dropped). Returns the rig
/// after the attempt ended at the confirmation window.
async fn unconfirmed_enter(activity: bool) -> (Rig, MessageId) {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let attempt = rig.spawn_deliver(id);
    rig.audited().await;
    if activity {
        rig.prompt("s1", "something else the session was told".into());
    }
    guarded(attempt).await.unwrap().unwrap();
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    (rig, id)
}

/// After an unconfirmed Enter the policy blocks the message for as long as
/// nobody resolves it, and an executor run for it types nothing and writes
/// nothing: no failure, no retry, no second paste.
async fn stays_blocked(rig: &mut Rig, id: MessageId) {
    let blocked = DeliveryStep::Blocked {
        reason: FailureReason::ProbablyDelivered,
    };
    let before = rig.org.status().unwrap();
    for _ in 0..2 {
        assert_eq!(rig.step(id), blocked);
        // The executor's one capture; it must not ask for a paste guard.
        rig.script(&[pi(IDLE)]);
        rig.deliver(id).await.unwrap();
        assert!(rig.typed(id), "{:?}", rig.effects());
        assert_eq!(rig.reads(), 0);
        assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);
        tokio::time::advance(Duration::from_secs(600)).await;
    }
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before);
}

/// The Enter was applied; no receipt and no activity followed. Held with
/// the token as the reason, and blocked: never an automatic retry.
#[tokio::test(start_paused = true)]
async fn token_visible_after_enter_blocks_retry() {
    let (mut rig, id) = unconfirmed_enter(false).await;
    assert_eq!(rig.snapshot(id).hold, Some(ExecutorHold::TokenVisible));
    assert!(!rig.rt.evidence.snapshot(id).unwrap().probably_landed);
    stays_blocked(&mut rig, id).await;
}

/// The same with the session active while the attempt waited: the hook for
/// our prompt was dropped, the turn is visibly running. No second paste.
#[tokio::test(start_paused = true)]
async fn dropped_prompt_with_activity_blocks_second_paste() {
    let (mut rig, id) = unconfirmed_enter(true).await;
    assert!(rig.rt.evidence.snapshot(id).unwrap().probably_landed);
    stays_blocked(&mut rig, id).await;
}

/// The audit of the Enter cannot be written for a while (the organisation
/// writer is held). The attempt does not wait for it and types nothing
/// again; the record that lands later carries the time of the Enter, not
/// the time it was written.
#[tokio::test(start_paused = true)]
async fn audit_stall_never_repeats_input_and_preserves_time() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let attempt = rig.spawn_deliver(id);
    rig.pasted().await;
    rig.hold();
    // The next append is the audit: the Enter's call has just returned.
    let seq = rig.entered().await;
    let sent = rig.now();
    assert!(rig.typed(id), "{:?}", rig.effects());

    guarded(attempt).await.unwrap().unwrap();

    let ended = rig.now();
    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.snapshot(id).hold, Some(ExecutorHold::TokenVisible));
    rig.release();
    let audit = rig.audited().await;
    assert_eq!(audit.seq, seq);
    assert_eq!(audit.ts, sent);
    assert!(audit.ts < ended);
    assert_eq!(audit.body["action"]["outcome"], "ok");
}

/// Four attempts that each type nothing (the owner's client is on the pane
/// when the paste is guarded). The executor fails the first three for
/// their retries, which the policy times 1, 2 and 4 seconds later, and
/// leaves the fourth, the final one by the policy's count, to the policy.
/// Nothing is ever pasted.
#[tokio::test(start_paused = true)]
async fn proven_no_effect_retries_1_2_4_then_final() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let before = rig.org.status().unwrap();
    for (attempt, delay) in [(1, Some(1)), (2, Some(2)), (3, Some(4)), (4, None)] {
        assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt });
        rig.script(&[pi(IDLE), focused()]);
        rig.deliver(id).await.unwrap();
        assert_eq!((rig.pastes(), rig.reads()), (0, 0), "attempt {attempt}");
        let snapshot = rig.snapshot(id);
        assert_eq!(snapshot.hold, None, "attempt {attempt}");
        let Some(delay) = delay else {
            // The final attempt: no failure from the executor.
            assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
            break;
        };
        assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
        let step = rig.step(id);
        assert!(matches!(step, DeliveryStep::RetryAt { .. }), "{step:?}");
        // Not a moment before its delay has passed.
        tokio::time::advance(Duration::from_secs(delay) - Duration::from_millis(1)).await;
        let step = rig.step(id);
        assert!(matches!(step, DeliveryStep::RetryAt { .. }), "{step:?}");
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    // Four attempts and three failures were written, and no fourth failure.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 7);
    tokio::time::advance(Duration::from_secs(3)).await;
    let failed = DeliveryStep::Fail {
        reason: FailureReason::ConfirmationTimeout,
    };
    assert_eq!(rig.step(id), failed);
}

/// Attempt 1 was armed, typed nothing and was failed for its retry. Before
/// the retry the session reports the exact reference for attempt 1's scope
/// (the owner pasted and submitted it himself, say). The next run of the
/// executor finds the receipt: no attempt 2, no paste, delivered.
#[tokio::test(start_paused = true)]
async fn receipt_between_failure_and_retry_cancels() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), focused()]);
    rig.deliver(id).await.unwrap();
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
    let before = rig.org.status().unwrap();
    rig.prompt("s1", inbox_reference(id));
    tokio::time::advance(Duration::from_secs(1)).await;

    // The executor's one capture: a paste guard would find no frame.
    rig.script(&[pi(IDLE)]);
    rig.deliver(id).await.unwrap();

    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
    assert_eq!(snapshot.message.last_attempt.map(|a| a.attempt), Some(1));
    // Only `Delivered` was written.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 1);
}

// ---------------------------------------------------------------------------
// Activity after an attempt that typed nothing
// ---------------------------------------------------------------------------

/// The message's first attempt is armed and types nothing (the owner's
/// client is on the pane at the paste guard), and the session is active
/// around it: its own turn started, which is why the latch is set although
/// nothing of ours was typed. The executor records the paste as not
/// started, and history then discounts the latch: the message stays
/// retryable. In both orders: the activity before that record, and after.
#[tokio::test(start_paused = true)]
async fn activity_after_zero_effect_failure_stays_retryable() {
    for early in [true, false] {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        rig.script(&[pi(IDLE), focused()]);
        let armed = rig.wakes();
        let attempt = rig.spawn_deliver(id);
        let other = || "something else the session was told".to_string();
        if early {
            // Armed, and parked before the paste guard's paced capture.
            rig.armed_since(armed).await;
            rig.prompt("s1", other());
        }
        guarded(attempt).await.unwrap().unwrap();
        if !early {
            rig.prompt("s1", other());
        }

        assert!(rig.rt.evidence.snapshot(id).unwrap().probably_landed);
        rig.copy_evidence(id);
        assert_eq!((rig.pastes(), rig.reads()), (0, 0), "early: {early}");
        assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
        tokio::time::advance(Duration::from_secs(1)).await;
        let step = rig.step(id);
        assert_eq!(
            step,
            DeliveryStep::PasteNow { attempt: 2 },
            "early: {early}"
        );
    }
}

/// Cancellation before the paste leaves cleanup as the only producer of
/// NotStarted. Later session activity must still allow a no-effect retry.
#[tokio::test(start_paused = true)]
async fn activity_after_pre_paste_cancellation_stays_retryable() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    rig.rt.cancel.cancel();
    rig.release();
    rig.fold_rest();
    let delivered = guarded(attempt).await.unwrap();
    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.keys()), (0, 0));
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
    assert_eq!(rig.snapshot(id).hold, None);

    rig.prompt("s1", "another task, not the message reference".into());
    assert!(rig.rt.evidence.snapshot(id).unwrap().probably_landed);
    rig.copy_evidence(id);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });
}

/// The same activity when an earlier attempt of the message was applied, or
/// has an unknown outcome: that paste may be what the session is working
/// on, so the latch stays in force and the message is blocked, although the
/// current attempt typed nothing. An exact receipt still wins.
#[tokio::test(start_paused = true)]
async fn prior_applied_or_unknown_attempt_keeps_activity_latch() {
    for prior in [APPLIED, UNKNOWN] {
        let mut rig = Rig::attempt().await;
        let id = rig.ready_message().await;
        // Attempt 1 leaves a potentially applied paste and a hold. Whether
        // a failed look returns an error is not the latch's contract.
        rig.script(&[pi(IDLE), pi(IDLE)]);
        if prior == UNKNOWN {
            rig.tmux_gate
                .fail_next_after_effect(Effect::PasteText)
                .unwrap();
        }
        let _ = rig.deliver(id).await;
        let first = rig.snapshot(id);
        assert_eq!(first.hold, Some(ExecutorHold::InputOutcomeUnknown));
        assert_eq!(rig.pastes(), 1, "{prior:?}");

        // The owner retries, accepting the risk: the recipient's job
        // releases the latch and fails the attempt for its retry. The
        // editor is empty and quiet again by then.
        let held = first.last_attempt_seq.unwrap();
        rig.rt.evidence.release(id, held).unwrap();
        let retry = HistoryUpdate::OwnerRetry {
            id,
            attempt_seq: held,
        };
        rig.rt.history.record(retry, rig.now()).unwrap();
        let failed = rig
            .commit(OrgCommand::DeliveryFailed {
                message_id: id,
                reason: "retried by the owner".into(),
                final_failure: false,
            })
            .await;
        rig.folded(failed).await;
        let observed = HistoryUpdate::Observed {
            recipient: worker(),
            observation: idle_observation(),
        };
        rig.rt.history.record(observed, rig.now()).unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });

        // Attempt 2 types nothing, and the session is active after it.
        rig.script(&[pi(IDLE), focused()]);
        rig.deliver(id).await.unwrap();
        assert_eq!((rig.pastes(), rig.reads()), (1, 0), "{prior:?}");
        assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
        rig.prompt("s1", "something else the session was told".into());
        rig.copy_evidence(id);
        tokio::time::advance(Duration::from_secs(2)).await;
        let blocked = DeliveryStep::Blocked {
            reason: FailureReason::ProbablyDelivered,
        };
        assert_eq!(rig.step(id), blocked, "{prior:?}");

        rig.prompt("s1", inbox_reference(id));
        rig.copy_evidence(id);
        let step = rig.step(id);
        assert!(matches!(step, DeliveryStep::Confirm { .. }), "{step:?}");
    }
}

// ---------------------------------------------------------------------------
// Cleanup under a stalled or lost organisation write, and zero-effect exits
// ---------------------------------------------------------------------------

/// A reservation of the worker and its pane that acquires and returns.
async fn acquires(rig: &Rig) -> Result<(), ReservationError> {
    let acquired = rig.rt.control.run_reserved(
        rig.reservation(),
        |_| async { Ok::<_, ReservationError>(()) },
        no_cleanup,
    );
    guarded(acquired).await
}

/// The attempt typed nothing and its failure cannot be written: the
/// organisation writer stalls for longer than cleanup may wait. Cleanup
/// retains a hold instead and succeeds, so the agent is not quarantined and
/// a later reservation acquires while the writer still stalls. The hold
/// stands when the failure lands after all: no retry is granted.
#[tokio::test(start_paused = true)]
async fn org_stall_in_cleanup_holds_without_quarantine() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), focused()]);
    let (before, armed) = (rig.org.status().unwrap(), rig.wakes());
    let attempt = rig.spawn_deliver(id);
    // The attempt is committed and armed; every later append stalls.
    rig.armed_since(armed).await;
    // The retained arm also completes a waiter registered after the event.
    rig.armed_since(armed).await;
    rig.hold();

    guarded(attempt).await.unwrap().unwrap();

    assert_eq!((rig.pastes(), rig.reads()), (0, 0));
    assert_eq!(rig.org.status().unwrap(), before + 1);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    acquires(&rig).await.unwrap();

    rig.release();
    rig.folded(before + 2).await;
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, Some(ExecutorHold::InputOutcomeUnknown));
    tokio::time::advance(Duration::from_secs(60)).await;
    let step = rig.step(id);
    assert!(matches!(step, DeliveryStep::Blocked { .. }), "{step:?}");
}

/// One recipient's attempt waits on a stalled append. Control work for
/// another agent and pane is not behind it.
#[tokio::test(start_paused = true)]
async fn stalled_append_does_not_block_other_recipient_control() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), focused()]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);

    let other = ReservationRequest::new(
        "demo/other".parse().unwrap(),
        Some(PaneId::parse("%2").unwrap()),
        ReservationKind::Observe,
        WaitPolicy::Wait,
        Instant::now() + ATTEMPT_WORK_BUDGET,
    );
    let ran = rig.rt.control.run_reserved(
        other,
        |_| async { Ok::<_, ReservationError>(()) },
        no_cleanup,
    );
    guarded(ran).await.unwrap();
    assert!(!attempt.is_finished());
    assert_eq!(rig.org.status().unwrap(), before);

    rig.release();
    guarded(attempt).await.unwrap().unwrap();
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Queued);
}

/// The second attempt of a message is committed and never folded. History
/// knows the message's first attempt only, so nothing can be recorded or
/// held under the second: cleanup fails, and the agent is quarantined.
#[tokio::test(start_paused = true)]
async fn cleanup_failure_quarantines() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    // Attempt 1 types nothing and is failed for its retry, folded by hand.
    rig.script(&[pi(IDLE), focused()]);
    let first = rig.spawn_deliver(id);
    let attempted = rig.committed().await;
    rig.apply(&attempted);
    let failed = rig.committed().await;
    assert_eq!(failed.kind, "msg.delivery_failed");
    rig.apply(&failed);
    guarded(first).await.unwrap().unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(rig.step(id), DeliveryStep::PasteNow { attempt: 2 });

    rig.script(&[pi(IDLE), pi(IDLE)]);
    let second = rig.spawn_deliver(id);
    let attempted = rig.committed().await;
    assert_eq!(attempted.kind, "msg.delivery_attempted");

    // Work waits for the fold until its deadline, cleanup until its own.
    let delivered = guarded(second).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    // Nothing was written or held for the attempt nobody could account for.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), attempted.seq);
    assert_eq!(rig.snapshot(id).hold, None);
    let refused = acquires(&rig).await.unwrap_err();
    assert!(
        matches!(refused, ReservationError::Quarantined { .. }),
        "{refused:?}"
    );
}

/// Whoever asked for the attempt goes away while its commit is on its way.
/// The control supervisor owns the attempt: it still runs and settles.
#[tokio::test(start_paused = true)]
async fn client_gone_still_settles() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), focused()]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    attempt.abort();
    assert!(guarded(attempt).await.unwrap_err().is_cancelled());
    rig.release();

    // The attempt, then its failure for a retry: it typed nothing.
    rig.folded(before + 2).await;
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!((snapshot.hold, rig.pastes()), (None, 0));
    acquires(&rig).await.unwrap();
}

/// Shutdown begins after the attempt's commit and before its paste: no
/// input, and cleanup still accounts for the attempt by failing it.
#[tokio::test(start_paused = true)]
async fn cancel_before_effect_is_zero_effect() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    rig.rt.cancel.cancel();
    rig.release();
    rig.fold_rest();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(delivered, Err(MessageError::Unavailable(_))),
        "{delivered:?}"
    );
    // The paste guard's frame was never read.
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
}

/// The work deadline passes while the attempt waits for its own fold. The
/// fold arrives during cleanup: the attempt is known, typed nothing, and is
/// failed for a retry.
#[tokio::test(start_paused = true)]
async fn timeout_before_effect_accounts_attempt() {
    let mut rig = Rig::hand().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE)]);
    let deadline = Instant::now() + Duration::from_secs(1);
    let attempt = tokio::spawn(deliver(rig.rt.clone(), id, deadline));
    let attempted = rig.committed().await;
    assert_eq!(attempted.kind, "msg.delivery_attempted");
    // Move past the work deadline before supplying the fold. This paused,
    // single-threaded test relies on the supervisor being polled first;
    // it has no separate witness of entry into cleanup's fold wait.
    tokio::time::advance(Duration::from_secs(2)).await;
    rig.apply(&attempted);
    rig.fold_rest();

    let delivered = guarded(attempt).await.unwrap();

    assert!(
        matches!(
            delivered,
            Err(MessageError::Reservation(ReservationError::Timeout))
        ),
        "{delivered:?}"
    );
    assert_eq!((rig.pastes(), rig.reads()), (0, 3));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
    acquires(&rig).await.unwrap();
}

// ---------------------------------------------------------------------------
// The guard between the staged draft and the Enter, through the executor
// ---------------------------------------------------------------------------
//
// One driver: the first look after the paste shows the staged reference and
// allows the Enter; the Enter guard's own capture, every later look and
// cleanup's capture show the case's frame. Each case must end with one
// paste, no key, the message still Delivering, and a hold.

const NOT_SENT: ExecutorHold = ExecutorHold::EnterNotSent;
const NO_TOKEN: ExecutorHold = ExecutorHold::InputOutcomeUnknown;

async fn no_key(case: &str, frame: fn(MessageId) -> PaneCapture, hold: ExecutorHold) {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id)]);
    // More frames than the confirmation window has room for.
    let frames = 40;
    rig.script(&vec![frame(id); frames]);
    let before = rig.org.status().unwrap();

    let _ = rig.deliver(id).await;

    assert_eq!((rig.pastes(), rig.keys()), (1, 0), "{case}");
    // It read the case's frame at least twice (the guard or a look, and
    // cleanup), and stopped.
    let left = rig.reads() / 3;
    assert!(left > 0 && left <= frames - 2, "{case}: {left} frames left");
    let snapshot = rig.snapshot(id);
    assert_eq!(
        snapshot.message.status,
        DeliveryStatus::Delivering,
        "{case}"
    );
    assert_eq!(snapshot.hold, Some(hold), "{case}");
    // No failure: at most the audit of an Enter call that sent nothing.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    while let Ok(envelope) = rig.committed.try_recv() {
        let ours = envelope.seq > before && envelope.kind != "control.sent";
        assert!(!ours || envelope.kind == "msg.delivery_attempted", "{case}");
    }
}

macro_rules! no_key_tests {
    ($($name:ident: $hold:expr, $frame:expr;)*) => {$(
        #[tokio::test(start_paused = true)]
        async fn $name() {
            no_key(stringify!($name), $frame, $hold).await;
        }
    )*};
}

no_key_tests! {
    // The owner's client comes to the pane after the draft was seen. The
    // draft matches exactly, so the hold names the token, not a mismatch.
    focus_changes_before_guard_no_input: NOT_SENT,
        |id| with(staged(id), |capture| capture.focused = Some(true));
    exact_draft_guard_refusal_holds_token_visible: NOT_SENT,
        |id| with(staged(id), |capture| capture.inspection.synchronized = true);
    // tmux could not say whether a client is on the pane.
    unknown_focus_blocks: NOT_SENT,
        |id| with(staged(id), |capture| capture.focused = None);
    // A shell took the foreground: every screen fact is unknown.
    shell_before_enter_no_key: NOT_SENT,
        |id| with(staged(id), |capture| {
            capture.inspection.foreground_command = Some("zsh".into());
        });
    // Leading whitespace is part of the draft.
    leading_space_reference_no_enter: NOT_SENT,
        |id| drafted(&format!(" {}", inbox_reference(id)));
    // A draft that is not the reference at all.
    other_draft_no_enter: NO_TOKEN,
        |_| drafted("something the owner is typing");
    mismatched_or_unknown_staged_frame_never_blind_enter: NOT_SENT,
        |id| drafted(&format!("{} and more", inbox_reference(id)));
    // The reference in the transcript above an empty editor.
    same_reference_in_history_is_not_staged_proof: NOT_SENT,
        |id| showing(&inbox_reference(id));
    // A real pi 1.5.0 frame with its slash-command popup open.
    modal_before_enter_no_key: NO_TOKEN, |_| pi(POPUP);
}

/// A real pi editor with the slash-command popup open (the adapter's
/// fixture README has its `Captured:` line).
const POPUP: &str = include_str!(
    "../../../atm-pi-adapter/tests/fixtures/screen_p5_120x40-typed-popup_1.5.0.styled.txt"
);

/// Any client that is on the pane blocks, also beside one that is not: the
/// capture's focus sample is "some client is focused here".
#[tokio::test(start_paused = true)]
async fn any_focused_client_blocks() {
    let frame = |id| with(staged(id), |capture| capture.focused = Some(true));
    no_key("the Enter guard", frame, NOT_SENT).await;
    // And when the client is there from the first capture on: no attempt.
    // History's last observation, from before the reservation, said
    // unfocused. The executor records its own capture and the policy
    // decides on that: a wait, answered Ok, and not a refused paste guard.
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[focused(), focused()]);
    rig.deliver(id).await.unwrap();
    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert_eq!(
        (rig.reads(), rig.snapshot(id).message.last_attempt),
        (3, None)
    );
    let step = rig.step(id);
    let focused = WaitReason::OwnerFocused;
    assert!(
        matches!(step, DeliveryStep::Wait { reason, .. } if reason == focused),
        "{step:?}"
    );
}

/// Copy mode on the pane, and another agent's tag on it: no key for either.
/// The tag is refused by the control actor itself, which ends the keys.
#[tokio::test(start_paused = true)]
async fn copy_mode_and_foreign_tag_no_input() {
    let mode = |id| with(staged(id), |capture| capture.inspection.in_mode = true);
    no_key("copy mode", mode, NOT_SENT).await;
    let tag = |id| {
        with(staged(id), |capture| {
            capture.inspection.local_agent_tag = Some("demo/other".into());
        })
    };
    no_key("a foreign tag", tag, NOT_SENT).await;
}

/// The whole attempt with `change` applied to every frame it reads; whether
/// the paste and the Enter were sent.
async fn typed_with(change: fn(&mut PaneCapture)) -> bool {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    let (idle, draft) = (with(pi(IDLE), change), with(staged(id), change));
    rig.script(&[idle.clone(), idle, draft.clone(), draft.clone(), draft]);
    let _ = rig.deliver(id).await;
    rig.typed(id)
}

/// A capture reporting no client focused on this pane allows the attempt.
/// There is no separate selected-client fact in the capture.
#[tokio::test(start_paused = true)]
async fn unfocused_client_allows() {
    assert!(typed_with(|capture| capture.focused = Some(false)).await);
}

/// tmux before 3.7 does not report the bracketed-paste flag: allowed, for
/// the one printable ASCII line the reference is. A reported "off" refuses
/// the Enter as it refuses the paste.
#[tokio::test(start_paused = true)]
async fn bracket_unknown_ascii_allowed_false_refused() {
    assert!(typed_with(|capture| capture.inspection.bracketed_paste = None).await);
    let off = |id| {
        with(staged(id), |capture| {
            capture.inspection.bracketed_paste = Some(false);
        })
    };
    no_key("bracketed paste is off", off, NOT_SENT).await;
}

/// A capture in another format than the harness's adapter reads proves
/// nothing: every screen fact is unknown and neither input is allowed.
#[test]
fn capture_format_mismatch_no_input() {
    let id = MessageId::new(5);
    let (screen, reference) = (agent_screen(Harness::Pi).unwrap(), inbox_reference(id));
    for (input, frame) in [
        (GuardedInput::Paste, pi(IDLE)),
        (GuardedInput::Enter, staged(id)),
    ] {
        let facts = guard_facts(input, &frame, screen, &baseline(), &reference);
        assert!(guard_allows_input(&facts), "{facts:?}");
        let plain = with(frame, |capture| capture.format = CaptureFormat::Plain);
        let facts = guard_facts(input, &plain, screen, &baseline(), &reference);
        assert_eq!(facts.screen, ScreenFacts::default());
        assert!(!guard_allows_input(&facts), "{facts:?}");
    }
}

/// Real Claude 2.1.325 folder-trust dialogs, with "No, exit" selected (the
/// default) and with "Yes" selected (the adapter's fixture README has the
/// `Captured:` lines). The control read names the dialog, and no delivery
/// input is allowed on it, whichever row is selected: the executor never
/// answers a dialog.
#[test]
fn trust_default_no_never_gets_a_key() {
    use crate::org::agent_screen_tests::capture as shot_of;
    let screen = agent_screen(Harness::ClaudeCode).unwrap();
    let baseline = (PaneBaseline::adopted(100).with_harness("claude".into())).unwrap();
    let reference = inbox_reference(MessageId::new(123));
    for (selected, fixture) in [
        (
            false,
            include_str!(
                "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_A120-default-120x40_2.1.325.txt"
            ),
        ),
        (
            true,
            include_str!(
                "../../../atm-claude-adapter/tests/fixtures/screen_control_p1_A120-selected-120x40_2.1.325.txt"
            ),
        ),
    ] {
        let capture = shot_of(fixture, CaptureFormat::Ansi, Some(100), Some("claude"))
            .with_focus(Some(false));
        for input in [GuardedInput::Paste, GuardedInput::Enter] {
            let facts = guard_facts(input, &capture, screen, &baseline, &reference);
            assert!(
                matches!(&facts.control_dialog, ControlDialog::FolderTrust { selected_accept, .. } if *selected_accept == selected),
                "{facts:?}"
            );
            assert!(!guard_allows_input(&facts), "{facts:?}");
        }
    }
}

// ---------------------------------------------------------------------------
// The confirmation window and the inputs
// ---------------------------------------------------------------------------

/// The attempt's append takes longer than the confirmation window (and less
/// than the writer's reply deadline, so the commit succeeds). The window
/// started at the attempt's event and has ended before anything was typed:
/// no paste. An attempt that typed nothing is failed for its retry, where a
/// paste now could only be left staged in the editor.
#[tokio::test(start_paused = true)]
async fn no_paste_once_the_confirmation_window_has_ended() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    // The first capture; a paste guard and a look nobody may ask for.
    rig.script(&[pi(IDLE), pi(IDLE), staged(id)]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    let window = rig.rt.policy.settings().confirmation_timeout;
    tokio::time::advance(window).await;
    rig.release();

    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.effects().is_empty(), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 2 * 3);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.last_attempt_seq, Some(before + 1));
    assert_eq!(snapshot.message.status, DeliveryStatus::Queued);
    assert_eq!(snapshot.hold, None);
    // The attempt and its failure for the retry.
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 2);
}

/// The pre-paste check has no speculative margin. With 1 ms left it still
/// dispatches the paste; the subsequent paced look returns after the bound
/// and permits the separately guarded late Enter.
#[tokio::test(start_paused = true)]
async fn paste_is_dispatched_with_one_millisecond_left_in_confirmation_window() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[
        pi(IDLE),
        pi(IDLE),
        staged(id),
        staged(id),
        showing(&inbox_reference(id)),
    ]);
    let before = rig.org.status().unwrap();
    rig.hold();
    let attempt = rig.spawn_deliver(id);
    assert_eq!(rig.entered().await, before + 1);
    let window = rig.rt.policy.settings().confirmation_timeout;
    tokio::time::advance(window - Duration::from_millis(1)).await;
    rig.release();

    guarded(attempt).await.unwrap().unwrap();

    assert_eq!((rig.pastes(), rig.keys()), (1, 1));
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::TokenVisible));
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 2);
}

/// The look the executor is waiting for comes back after the window has
/// ended, and shows the staged reference: the Enter still goes out, behind
/// its guard like any other. Nothing waits for its receipt any more, so
/// the attempt is held. The session's prompt event arrives late and still
/// delivers the message, as attempt 1 and with no second paste.
///
/// Refusing the key at the bound would leave the reference staged in the
/// editor and the queue behind it waiting for the owner.
#[tokio::test(start_paused = true)]
async fn enter_after_the_window_is_sent_and_a_late_receipt_delivers() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_message().await;
    rig.script(&[pi(IDLE), pi(IDLE), staged(id), staged(id)]);
    rig.script(&[showing(&inbox_reference(id))]);
    let before = rig.org.status().unwrap();
    let attempt = rig.spawn_deliver(id);
    rig.pasted().await;
    // The executor is parked before its first look; the window ends.
    let window = rig.rt.policy.settings().confirmation_timeout;
    tokio::time::advance(window).await;

    guarded(attempt).await.unwrap().unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::TokenVisible));

    rig.prompt("s1", inbox_reference(id));
    // The executor's one capture: a paste guard would find no frame.
    rig.script(&[pi(IDLE)]);
    rig.deliver(id).await.unwrap();

    assert!(rig.typed(id), "{:?}", rig.effects());
    assert_eq!(rig.reads(), 0);
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
    assert_eq!(snapshot.message.last_attempt.map(|a| a.attempt), Some(1));
    // The attempt, the Enter's audit and the delivery.
    rig.rt.control.flush_audits().await;
    guarded(rig.org.snapshot()).await.unwrap();
    assert_eq!(rig.org.status().unwrap(), before + 3);
}

// ---------------------------------------------------------------------------
// The start line: typed as its own text, through the same guards
// ---------------------------------------------------------------------------

/// The whole attempt for a start line: its own text is pasted, the draft is
/// read as staged against that text, one Enter, and the session's prompt
/// event with that exact text confirms it.
#[tokio::test(start_paused = true)]
async fn a_start_line_is_typed_and_confirmed_as_its_own_text() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_start_line().await;
    let line = crate::org::start_line::start_reference(id);
    assert_eq!(
        line,
        format!("[{id}] New session: run the shell command atm me")
    );
    let staged = drafted(&line);
    rig.script(&[pi(IDLE), pi(IDLE), staged.clone(), staged]);
    let attempt = rig.spawn_deliver(id);
    rig.audited().await;
    assert_eq!(
        rig.effects(),
        [
            MockCall::PasteText {
                pane: "%1".into(),
                text: line.clone(),
            },
            MockCall::SendKeys {
                pane: "%1".into(),
                keys: "Enter".into(),
            },
        ]
    );
    assert_eq!(rig.snapshot(id).message.status, DeliveryStatus::Delivering);
    rig.prompt("s1", line);
    guarded(attempt).await.unwrap().unwrap();
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivered);
    assert_eq!(
        snapshot.message.receipt.map(|receipt| receipt.confirmation),
        Some("prompt_submit_exact_reference".to_string())
    );
}

/// Synthetic: narrow matcher/guard boundary frames. Claude uses the
/// recognized chrome and an ASCII split; pi uses stock pi 1.5.2 Editor.render,
/// one reserved cell, captured offline as Styled in private tmux.
/// Break caught: a wrapped draft authorizes Enter without an exact staged match.
#[test]
fn wrapped_start_lines_do_not_authorize_enter() {
    use crate::org::agent_screen_tests::capture as shot_of;
    let start = crate::org::start_line::start_reference(MessageId::new(123));
    assert_eq!(start.len(), 48);
    let resume = "[m123456] Run atm me; read its memory file; resume open work or report and stop.";
    assert_eq!(resume.len(), 80);
    for (reference, harness, command, columns, wrapped) in [
        (start.as_str(), Harness::ClaudeCode, "claude", 50_u16, false),
        (start.as_str(), Harness::ClaudeCode, "claude", 49, true),
        (start.as_str(), Harness::ClaudeCode, "claude", 40, true),
        (start.as_str(), Harness::Pi, "pi", 49, false),
        (start.as_str(), Harness::Pi, "pi", 48, true),
        (start.as_str(), Harness::Pi, "pi", 47, true),
        (start.as_str(), Harness::Pi, "pi", 40, true),
        (resume, Harness::ClaudeCode, "claude", 82, false),
        (resume, Harness::ClaudeCode, "claude", 81, true),
        (resume, Harness::Pi, "pi", 81, false),
        (resume, Harness::Pi, "pi", 80, true),
        (resume, Harness::Pi, "pi", 79, true),
    ] {
        let prefix = if harness == Harness::ClaudeCode {
            "❯\u{a0}"
        } else {
            ""
        };
        let first_row = usize::from(columns) - prefix.chars().count();
        let (first, rest) = reference.split_at(reference.len().min(first_row));
        let continuation = if rest.is_empty() {
            String::new()
        } else {
            format!("\n{rest}")
        };
        let rule = "─".repeat(usize::from(columns));
        let editor = format!("{rule}\n{prefix}{first}{continuation}\n{rule}\n");
        let text = match harness {
            Harness::ClaudeCode => format!(
                "✻ Worked for 1s · done 1 tool\n{editor}  ⏵⏵ auto mode on (shift+tab to cycle)\n"
            ),
            _ => format!("{editor}/project\n0.0%/272k\n"),
        };
        // Synthetic: cursor per stock pi 1.5.2 renderer, measured on these frames.
        let (text, cursor) = if harness == Harness::Pi {
            macro_rules! pi_frame {
                ($name:literal) => {
                    include_str!(concat!(
                        "../../tests/fixtures/pi/",
                        $name,
                        "-1.5.2.styled.txt"
                    ))
                };
            }
            let (fixture, cursor) = match columns {
                40 => (pi_frame!("start-40"), (14, 2)),
                47 => (pi_frame!("start-47"), (2, 2)),
                48 => (pi_frame!("start-48"), (2, 2)),
                49 => (pi_frame!("start-49"), (48, 1)),
                79 => (pi_frame!("resume-79"), (5, 2)),
                80 => (pi_frame!("resume-80"), (5, 2)),
                81 => (pi_frame!("resume-81"), (80, 1)),
                _ => panic!("unexpected pi fixture width: {columns}"),
            };
            (synthetic_body(fixture).to_owned(), Some(cursor))
        } else {
            (text, None)
        };
        let mut capture =
            shot_of(&text, CaptureFormat::Ansi, Some(100), Some(command)).with_focus(Some(false));
        capture.inspection.pane.width = columns;
        if let Some((column, row)) = cursor {
            capture.inspection.cursor_column = column;
            capture.inspection.cursor_row = row;
        }
        let screen = agent_screen(harness).unwrap();
        let baseline = PaneBaseline::adopted(100)
            .with_harness(command.into())
            .unwrap();
        let facts = guard_facts(GuardedInput::Enter, &capture, screen, &baseline, reference);
        let case = format!("{command}, {columns} columns, wrapped: {wrapped}, {reference:?}");
        assert_eq!(facts.screen.input, InputState::Draft, "{case}");
        assert_eq!(facts.screen.turn, TurnState::NotRunning, "{case}");
        assert_eq!(facts.control_dialog, ControlDialog::None, "{case}");
        assert_eq!(facts.staged, (!wrapped).then_some(true), "{case}");
        assert_eq!(guard_allows_input(&facts), !wrapped, "{case}");
        eprintln!("{case}; staged: {:?}; Enter: {}", facts.staged, !wrapped);
    }
}

/// The draft must match the start line's own text: the inbox reference in
/// its place gets no Enter, and the attempt is held for the owner.
#[tokio::test(start_paused = true)]
async fn a_start_line_staged_as_another_text_gets_no_enter() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_start_line().await;
    let line = crate::org::start_line::start_reference(id);
    rig.script(&[pi(IDLE), pi(IDLE), drafted(&line)]);
    rig.script(&vec![drafted(&inbox_reference(id)); 40]);
    let _ = rig.deliver(id).await;
    assert_eq!((rig.pastes(), rig.keys()), (1, 0));
    let snapshot = rig.snapshot(id);
    assert_eq!(snapshot.message.status, DeliveryStatus::Delivering);
    assert_eq!(snapshot.hold, Some(ExecutorHold::EnterNotSent));
}

/// A start line never goes into an editor that holds a draft.
#[tokio::test(start_paused = true)]
async fn a_start_line_is_never_typed_into_a_draft() {
    let mut rig = Rig::attempt().await;
    let id = rig.ready_start_line().await;
    let draft = drafted("something the owner is typing");
    rig.script(&[draft.clone(), draft]);
    let _ = rig.deliver(id).await;
    assert_eq!(rig.pastes(), 0, "{:?}", rig.effects());
    assert_eq!(rig.keys(), 0);
    assert_eq!(rig.snapshot(id).message.last_attempt, None);
}

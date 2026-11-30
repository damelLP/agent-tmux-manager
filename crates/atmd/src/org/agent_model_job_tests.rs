// Included in the clear rig module; the only effects are on the scripted tmux.
const MODEL_IDLE: &str = fixture!("pi", "live_model_initial_1.6.1.styled");
const MODEL_STAGED: &str = fixture!("pi", "live_model_model-staged_1.6.1.styled");
const MODEL_CHANGED: &str = fixture!("pi", "live_model_changed_1.6.1.styled");
const MODEL_EFFORT: &str = fixture!("pi", "live_model_thinking-staged_1.6.1.styled");
const MODEL_MISS: &str = fixture!("pi", "live_model_miss-staged_1.6.1.styled");
const MODEL_PICKER: &str = fixture!("pi", "live_model_picker_1.6.1.styled");
const MODEL_CANCELLED: &str = fixture!("pi", "live_model_picker-closed_1.6.1.styled");

use crate::server::methods::{CallContext as ModelCaller, CallerId, MethodError, MethodRouter};
use serde_json::{json as model_json, Value as ModelValue};

type ModelCall = tokio::task::JoinHandle<Result<ModelValue, MethodError>>;

async fn live_model(c: &Clearing, id: &str, window: u32, thinking: &str) {
    c.rig.registry.observe_live_model(
        "old".into(), Harness::Pi, u32::MAX - 1,
        crate::registry::LiveModel { id: id.into(), provider: "fakep".into(), context_window: window, thinking: thinking.into() },
    ).await.unwrap();
}

async fn model_rig() -> Clearing {
    model_rig_on(Rig::new().await).await
}

async fn model_rig_on(rig: Rig) -> Clearing {
    let mut c = Clearing::on(rig, Harness::Pi, Old::SameProcess).await;
    // A Ready seat's own bound row does not start a pane observation.
    live_model(&c, "alpha-1", 111_000, "medium").await;
    c.settled().await;
    assert_eq!(c.unread(), 0);
    c
}

fn model_request(c: &Clearing, model: &str, thinking: Option<&str>) -> ModelCall {
    let mut router = MethodRouter::default();
    crate::org::agent_methods::register_agent_methods(&mut router, c.agents.clone()).unwrap();
    let params = model_json!({"agent":"p/lead","model":model,"effort":thinking,"reason":"model probe","timeout_ms":5000});
    tokio::spawn(async move {
        router.call(ModelCaller {client_id: CallerId("test".into()), from_pane: None}, "agent.model", params).await
    })
}

fn model_inputs(c: &Clearing, idle: &str, staged: &str) {
    for frame in [idle, idle, idle, staged, staged, staged] {
        c.frame(frame);
    }
}

async fn model_awaiting(c: &mut Clearing, request: &mut ModelCall) {
    tokio::select! {
        actual = request => panic!("switch ended before waiting for its model observation: {actual:?}"),
        () = progress(&mut c.events, "model_awaiting_confirmation", Some("p/lead")) => {},
    }
}

#[tokio::test(start_paused = true)]
async fn model_switch_refuses_draft_and_types_nothing() {
    let c = model_rig().await;
    c.frame(MODEL_STAGED); // The operator's existing draft, even if it equals the request.
    let failure = model_request(&c, "fakep/gamma-3", None).await.unwrap().unwrap_err();
    assert_eq!(failure.0.code, "refused");
    assert!(failure.0.message.contains("empty and idle"), "{failure:?}");
    assert!(c.sent().is_empty());
    assert_eq!(c.agent().await.status, AgentStatus::Ready);
}

#[tokio::test(start_paused = true)]
async fn model_switch_holds_reservation_so_queued_mail_waits() {
    use crate::control::reservation::{ReservationError, WaitPolicy};
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    model_inputs(&c, MODEL_IDLE, MODEL_STAGED);
    c.frame(MODEL_CHANGED);
    let mut call = model_request(&c, "fakep/gamma-3", None);
    model_awaiting(&mut c, &mut call).await;
    let mut delivery = request("p/lead", Some("%1"), ReservationKind::Delivery);
    delivery.wait = WaitPolicy::Refuse;
    let result: Result<(), AgentError> = c.rig.control.run_reserved(delivery.clone(), |r| async move {
        r.paste(&pane("%1"), lead(), "queued mail".into()).await?;
        Ok(())
    }, cleanup).await;
    assert!(matches!(result, Err(AgentError::Reservation(ReservationError::Busy { .. }))));
    assert_eq!(c.sent(), ["paste %1 /model fakep/gamma-3", "keys %1 Enter"]);
    live_model(&c, "gamma-3", 333_000, "medium").await;
    call.await.unwrap().unwrap();
    assert_eq!(committed_kinds(&mut committed), ["agent.model_changed"]);
}

#[tokio::test(start_paused = true)]
async fn model_switch_marks_stuck_without_confirmation_by_deadline() {
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    model_inputs(&c, MODEL_IDLE, MODEL_STAGED);
    for _ in 0..64 { c.frame(MODEL_CHANGED); } // Empty editor alone does not prove a switch.
    let mut call = model_request(&c, "fakep/gamma-3", None);
    model_awaiting(&mut c, &mut call).await;
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let failure = call.await.unwrap().unwrap_err();
    assert!(failure.0.message.contains("confirmed"), "{failure:?}");
    c.assert_stuck_with("live model: unknown").await;
    assert_eq!(c.sent(), ["paste %1 /model fakep/gamma-3", "keys %1 Enter"]);
    assert_eq!(committed_kinds(&mut committed), ["agent.stuck", "msg.sent"]);
}

#[tokio::test(start_paused = true)]
async fn model_switch_escapes_pi_picker_and_refuses() {
    let c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    model_inputs(&c, MODEL_IDLE, MODEL_MISS);
    for frame in [MODEL_PICKER, MODEL_PICKER, MODEL_PICKER, MODEL_CANCELLED] { c.frame(frame); }
    let failure = model_request(&c, "fakep/no-such-id", None).await.unwrap().unwrap_err();
    assert_eq!(failure.0.code, "refused");
    assert!(failure.0.message.contains("no exact model"), "{failure:?}");
    assert_eq!(c.sent(), ["paste %1 /model fakep/no-such-id", "keys %1 Enter", "keys %1 Escape"]);
    assert_eq!(c.agent().await.status, AgentStatus::Ready);
    assert!(committed_kinds(&mut committed).is_empty());
}

#[tokio::test(start_paused = true)]
async fn model_switch_stops_after_escape_when_a_late_model_arrives() {
    use crate::org::message_service_tests::{spawn_polled, ObservedTmux};
    use std::sync::Mutex;

    let mut rig = Rig::new().await;
    let mock = rig.client.mock();
    let registry = Mutex::new(Some(rig.registry.clone()));
    let client = ObservedTmux {
        inner: rig.client.clone(),
        on_raw: Arc::new(move |subcommand, pending| {
            if subcommand != "list-panes" || pending || !mock.calls().iter().any(|call| {
                matches!(call, MockCall::SendKeys { pane, keys } if pane == "%1" && keys == "Escape")
            }) {
                return;
            }
            if let Some(registry) = registry.lock().unwrap().take() {
                // Enqueue the late observation during the first post-Escape
                // capture, before the job can make its next registry read.
                spawn_polled(async move {
                    registry.observe_live_model(
                        "old".into(),
                        Harness::Pi,
                        u32::MAX - 1,
                        crate::registry::LiveModel {
                            id: "beta-2".into(),
                            provider: "fakep".into(),
                            context_window: 222_000,
                            thinking: "off".into(),
                        },
                    ).await.unwrap();
                });
            }
        }),
    };
    rig.control = spawn_control_with_org(
        Box::new(client), rig.registry.clone(), rig.org.clone(), rig.cancel.child_token(),
    ).0;
    let c = model_rig_on(rig).await;
    let mut committed = c.rig.org.committed.subscribe();
    model_inputs(&c, MODEL_IDLE, MODEL_MISS);
    // Even while the old picker is visible in the first post-Escape capture,
    // a newer observation is enough to stop. Leave a sentinel capture queued.
    for frame in [MODEL_PICKER, MODEL_PICKER, MODEL_PICKER, MODEL_PICKER, MODEL_CANCELLED] {
        c.frame(frame);
    }
    let failure = model_request(&c, "fakep/no-such-id", None).await.unwrap().unwrap_err();
    assert_eq!(c.sent(), ["paste %1 /model fakep/no-such-id", "keys %1 Enter", "keys %1 Escape"]);
    assert_eq!(c.unread(), 3, "recaptured after the late model observation: {failure:?}");
    assert_eq!(failure.0.code, "refused");
    assert_model_stuck(&c, &mut committed, "dismissing the picker", "fakep/beta-2", "off").await;
}

/// A forced smaller window; register actual context tokens, not a rounded view.
async fn start_overflow_switch(c: &mut Clearing) -> ModelCall {
    c.rig.registry.apply_lifecycle_event(
        "old".into(),
        LifecycleEvent::ContextUpdate { tokens: None, current_tokens: Some(100_000), context_window_size: Some(111_000), cost_usd: None },
        Harness::Pi, Some(u32::MAX - 1), Some("%1".into()),
    ).await.unwrap();
    model_inputs(c, MODEL_IDLE, MODEL_STAGED);
    c.frame(MODEL_CHANGED);
    let mut call = model_request(c, "fakep/gamma-3", Some("high"));
    model_awaiting(c, &mut call).await;
    // Synthetic: the staged line has the original ID, not the fixture's target.
    let restore = MODEL_STAGED.replace("/model fakep/gamma-3", "/model fakep/alpha-1");
    model_inputs(c, MODEL_CHANGED, &restore);
    c.frame(MODEL_IDLE);
    live_model(c, "gamma-3", 32_000, "off").await;
    model_awaiting(c, &mut call).await;
    call
}

#[tokio::test(start_paused = true)]
async fn model_switch_restores_model_and_thinking_when_window_is_too_small() {
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    let mut call = start_overflow_switch(&mut c).await;
    let effort = MODEL_EFFORT.replace("/thinking high", "/thinking medium");
    model_inputs(&c, MODEL_IDLE, &effort);
    live_model(&c, "alpha-1", 111_000, "off").await;
    model_awaiting(&mut c, &mut call).await;
    live_model(&c, "alpha-1", 111_000, "medium").await;
    let failure = call.await.unwrap().unwrap_err();
    assert!(failure.0.message.contains("context uses 100000 tokens"), "{failure:?}");
    assert!(failure.0.message.contains("restored fakep/alpha-1"), "{failure:?}");
    assert_eq!(c.agent().await.status, AgentStatus::Ready);
    assert!(committed_kinds(&mut committed).is_empty());
    assert_eq!(c.sent(), ["paste %1 /model fakep/gamma-3", "keys %1 Enter",
        "paste %1 /model fakep/alpha-1", "keys %1 Enter", "paste %1 /thinking medium", "keys %1 Enter"]);
}

#[tokio::test(start_paused = true)]
async fn model_switch_overflow_without_restore_confirmation_stays_stuck() {
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    let call = start_overflow_switch(&mut c).await;
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let failure = call.await.unwrap().unwrap_err();
    assert!(failure.0.message.contains("confirmed"), "{failure:?}");
    c.assert_stuck_with("fakep/gamma-3").await;
    assert_eq!(c.sent(), ["paste %1 /model fakep/gamma-3", "keys %1 Enter",
        "paste %1 /model fakep/alpha-1", "keys %1 Enter"]);
    assert_eq!(committed_kinds(&mut committed), ["agent.stuck", "msg.sent"]);
}

#[tokio::test(start_paused = true)]
async fn model_switch_records_model_changed_event() {
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    let call = start_model_thinking(&mut c).await;
    assert!(committed_kinds(&mut committed).is_empty(), "model alone did not confirm thinking");
    live_model(&c, "gamma-3", 333_000, "high").await;
    let result = call.await.unwrap().unwrap();
    assert_eq!(result, model_json!({"agent_id":"p/lead","session_id":"old"}));
    let event = committed.try_recv().unwrap();
    assert_eq!(event.kind, "agent.model_changed");
    assert_eq!(event.body, model_json!({"agent_id":"p/lead","session_id":"old",
        "from":{"id":"fakep/alpha-1","effort":"medium"},
        "to":{"id":"fakep/gamma-3","effort":"high"},
        "by":"owner","reason":"model probe","outside_list":false}));
    assert!(committed_kinds(&mut committed).is_empty());
    let agent = c.agent().await;
    assert_eq!(agent.session_id.as_ref().unwrap().as_str(), "old");
    assert_eq!(agent.status, AgentStatus::Ready);
    assert_eq!(c.sent(), ["paste %1 /model fakep/gamma-3", "keys %1 Enter", "paste %1 /thinking high", "keys %1 Enter"]);
}

/// Drive a confirmed switch as far as the submitted thinking command.
async fn start_model_thinking(c: &mut Clearing) -> ModelCall {
    model_inputs(c, MODEL_IDLE, MODEL_STAGED);
    c.frame(MODEL_CHANGED);
    let mut call = model_request(c, "fakep/gamma-3", Some("high"));
    model_awaiting(c, &mut call).await;
    model_inputs(c, MODEL_CHANGED, MODEL_EFFORT);
    live_model(c, "gamma-3", 333_000, "medium").await;
    model_awaiting(c, &mut call).await;
    call
}

async fn assert_model_stuck(
    c: &Clearing,
    committed: &mut broadcast::Receiver<Arc<crate::eventlog::Envelope>>,
    stage: &str,
    model: &str,
    thinking: &str,
) {
    let event = committed.try_recv().unwrap();
    assert_eq!(event.kind, "agent.stuck");
    let reason = event.body["reason"].as_str().unwrap();
    assert!(reason.contains(stage), "{reason}");
    assert!(reason.contains(model) && reason.contains(thinking), "{reason}");
    let agent = c.agent().await;
    assert_eq!(agent.status, AgentStatus::Stuck);
    assert_eq!(agent.reason.as_deref(), Some(reason));
    let notice = committed.try_recv().unwrap();
    assert_eq!(notice.kind, "msg.sent");
    assert_eq!(notice.body["body"], format!("agent p/lead: {reason}"));
    assert!(committed_kinds(committed).is_empty());
}

#[tokio::test(start_paused = true)]
async fn model_switch_failed_journal_write_names_the_live_model() {
    let rig = Rig::gated_with_failure(None, Some("agent.model_changed")).await;
    let mut c = model_rig_on(rig).await;
    let mut committed = c.rig.org.committed.subscribe();
    let call = start_model_thinking(&mut c).await;
    live_model(&c, "gamma-3", 333_000, "high").await;
    let failure = call.await.unwrap().unwrap_err();
    assert_eq!(failure.0.code, "timeout");
    assert_model_stuck(&c, &mut committed, "journal record", "fakep/gamma-3", "high").await;
}

#[tokio::test(start_paused = true)]
async fn model_switch_failed_thinking_step_names_the_live_model() {
    let mut c = model_rig().await;
    let mut committed = c.rig.org.committed.subscribe();
    let call = start_model_thinking(&mut c).await;
    // pi reports a level, but not the one asked for. Name this observation,
    // not the requested level or the one from the initial model confirmation.
    live_model(&c, "gamma-3", 333_000, "low").await;
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    let failure = call.await.unwrap().unwrap_err();
    assert_eq!(failure.0.code, "refused");
    assert_model_stuck(&c, &mut committed, "thinking change", "fakep/gamma-3", "low").await;
}

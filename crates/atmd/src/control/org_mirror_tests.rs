use super::*;
use crate::control::reservation::*;
use atm_tmux::{mock::MockCall, MockTmuxClient};
use std::{future::Future, task::Poll, time::Duration};
use tokio_util::sync::CancellationToken;

// A transient snapshot error must not terminate the worker or misclassify a
// healthy organisation. The source controls completion, not the org's health.
type SnapshotResult = Result<PaneAdmissions, crate::org::OrgServiceError>;
type SnapshotFuture = std::pin::Pin<Box<dyn Future<Output = SnapshotResult> + Send>>;
type SnapshotRequests =
    tokio::sync::mpsc::UnboundedReceiver<tokio::sync::oneshot::Sender<SnapshotResult>>;
fn snapshot_source() -> (
    impl FnMut(OrgHandle) -> SnapshotFuture + Send,
    SnapshotRequests,
) {
    let (requests, receive) = tokio::sync::mpsc::unbounded_channel();
    (
        move |_| {
            let (reply, response) = tokio::sync::oneshot::channel();
            requests.send(reply).unwrap();
            Box::pin(async move { response.await.unwrap() })
        },
        receive,
    )
}

#[tokio::test]
async fn reservation_mirror_projects_only_pane_admission_facts() {
    use atm_org::{Address, MessageContent, MessageKind, OrgCommand};

    const HISTORY_MARKER: &str = "unrelated durable history payload";
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let now = chrono::Utc::now();
    let clearing: atm_org::AgentId = "p/a".parse().unwrap();
    let moved: atm_org::AgentId = "p/b".parse().unwrap();
    for command in [
        OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: "/private".into(),
            move_root: false,
        },
        OrgCommand::Adopt {
            agent_id: clearing.clone(),
            pane: "%1".into(),
            session_id: Some("prior-session".into()),
        },
        OrgCommand::Clear {
            agent_id: clearing.clone(),
        },
        OrgCommand::Adopt {
            agent_id: moved.clone(),
            pane: "%2".into(),
            session_id: Some("before-move".into()),
        },
        OrgCommand::Down {
            agent_id: moved.clone(),
            reason: "moving".into(),
        },
        OrgCommand::Adopt {
            agent_id: moved,
            pane: "%3".into(),
            session_id: Some("after-move".into()),
        },
    ] {
        org.execute(command, now).await.unwrap();
    }
    for _ in 0..32 {
        org.execute(
            OrgCommand::SendMessage(MessageContent {
                from: Address::Owner,
                to: Address::Owner,
                kind: MessageKind::Note,
                body: HISTORY_MARKER.repeat(72),
                attachments: vec![],
                task: None,
                delivery_notice: None,
                post: None,
            }),
            now,
        )
        .await
        .unwrap();
    }
    let mut mirror = Mirror::start(org);
    let facts = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match mirror.view() {
                View::Ready(facts) => break facts,
                View::Loading => mirror.changed().await,
                View::Unavailable => panic!("healthy mirror stopped during projection"),
            }
        }
    })
    .await
    .unwrap();
    mirror.stop().await;
    cancel.cancel();
    use crate::org::PaneAdmission;
    assert_eq!(
        *facts,
        PaneAdmissions::from([
            (
                "%1".into(),
                PaneAdmission {
                    clearing_agent: Some(clearing),
                    excluded_session_id: Some("prior-session".into()),
                },
            ),
            (
                "%3".into(),
                PaneAdmission {
                    clearing_agent: None,
                    excluded_session_id: None,
                },
            ),
        ]),
        "mirror should contain only current pane facts"
    );
}

#[tokio::test]
async fn reservation_mirror_recovers_from_transient_snapshot_error() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let (source, mut snapshots) = snapshot_source();
    let mut mirror = Mirror::start_with_snapshot(org.clone(), source);
    snapshots
        .recv()
        .await
        .unwrap()
        .send(Ok(PaneAdmissions::default()))
        .unwrap();
    while !matches!(mirror.view(), View::Ready(_)) {
        mirror.changed().await;
    }
    org.execute(
        atm_org::OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: "/private".into(),
            move_root: false,
        },
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    let snapshot = org.pane_admissions().await.unwrap();
    let failed = snapshots.recv().await.unwrap();
    tokio::time::pause();
    let before = tokio::time::Instant::now();
    failed
        .send(Err(crate::org::OrgServiceError::Timeout))
        .unwrap();
    let retry = snapshots.recv().await.expect("healthy mirror must retry");
    assert!(tokio::time::Instant::now() > before, "retry must be paced");
    assert_eq!(org.status().unwrap(), 1);
    assert!(matches!(mirror.view(), View::Loading));
    retry.send(Ok(snapshot)).unwrap();
    while !matches!(mirror.view(), View::Ready(_)) {
        mirror.changed().await;
    }
    mirror.stop().await;
    cancel.cancel();
}

#[tokio::test]
async fn reservation_transient_snapshot_failure_keeps_send_parked_until_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let (source, mut snapshots) = snapshot_source();
    let mirror = Mirror::start_with_snapshot(org.clone(), source);
    let mock = MockTmuxClient::new();
    let (control, actor) = super::super::spawn_control_with_audit(
        Box::new(mock.clone()),
        crate::registry::spawn_registry(),
        mirror,
        cancel.clone(),
        |_, _| async { Ok(Vec::new()) },
    );
    let first = snapshots.recv().await.unwrap();
    tokio::time::pause();
    let c = control.clone();
    let mut send = Box::pin(async move { c.send("%1".into(), "recovered".into()).await });
    std::future::poll_fn(|cx| {
        assert!(send.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let send = tokio::spawn(send);
    control
        .prepare_spawn(Some("%999".into()), Some("/private".into()), None, None)
        .await
        .unwrap();
    first
        .send(Err(crate::org::OrgServiceError::Unavailable(
            "organisation queue: full".into(),
        )))
        .unwrap();
    let retry = snapshots.recv().await.expect("healthy mirror must retry");
    control
        .prepare_spawn(Some("%999".into()), Some("/private".into()), None, None)
        .await
        .unwrap();
    assert_eq!(org.status().unwrap(), 0);
    assert!(!send.is_finished());
    assert!(!mock
        .calls()
        .iter()
        .any(|c| matches!(c, MockCall::PasteText { .. } | MockCall::SendKeys { .. })));
    mock.set_next_raw_output("0 1");
    crate::control::legacy_survey_test::mock_shell(&mock, "%1");
    retry.send(Ok(PaneAdmissions::default())).unwrap();
    assert_eq!(send.await.unwrap().unwrap(), "%1");
    assert_eq!(
        mock.calls()
            .iter()
            .filter(|c| matches!(c, MockCall::PasteText { .. } | MockCall::SendKeys { .. }))
            .count(),
        2
    );
    cancel.cancel();
    actor.await.unwrap();
}

#[tokio::test]
async fn reservation_committed_clear_parks_input_until_mirror_refresh() {
    use atm_org::OrgCommand;

    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let now = chrono::Utc::now();
    let id: atm_org::AgentId = "p/a".parse().unwrap();
    for command in [
        OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: "/private".into(),
            move_root: false,
        },
        OrgCommand::Adopt {
            agent_id: id.clone(),
            pane: "%1".into(),
            session_id: Some("old-session".into()),
        },
    ] {
        org.execute(command, now).await.unwrap();
    }
    let (source, mut snapshots) = snapshot_source();
    let mut mirror = Mirror::start_with_snapshot(org.clone(), source);
    snapshots
        .recv()
        .await
        .unwrap()
        .send(Ok(org.pane_admissions().await.unwrap()))
        .unwrap();
    while !matches!(mirror.view(), View::Ready(_)) {
        mirror.changed().await;
    }
    let mock = MockTmuxClient::new();
    let (control, actor) = super::super::spawn_control_with_audit(
        Box::new(mock.clone()),
        crate::registry::spawn_registry(),
        mirror,
        cancel.clone(),
        |_, _| async { Ok(Vec::new()) },
    );
    org.execute(
        OrgCommand::Clear {
            agent_id: id.clone(),
        },
        now,
    )
    .await
    .unwrap();
    let refresh = snapshots.recv().await.unwrap();
    let refreshed = org.pane_admissions().await.unwrap();
    let sender = control.clone();
    let mut input = Box::pin(async move {
        sender
            .type_spawn_command("%1".into(), "fixture".into())
            .await
    });
    std::future::poll_fn(|cx| {
        assert!(input.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let input = tokio::spawn(input);
    control
        .prepare_spawn(Some("%999".into()), Some("/private".into()), None, None)
        .await
        .unwrap();
    assert!(
        !input.is_finished(),
        "the old cursor must park admitted input"
    );
    let has_input = || {
        mock.calls()
            .iter()
            .any(|call| matches!(call, MockCall::PasteText { .. } | MockCall::SendKeys { .. }))
    };
    assert!(!has_input());
    refresh.send(Ok(refreshed)).unwrap();
    let result = input.await.unwrap();
    assert!(matches!(
        result,
        Err(super::super::ServiceError::Control(crate::control::ControlError::AgentClearing {
            pane, agent
        })) if pane == "%1" && agent == id
    ));
    assert!(!has_input());
    cancel.cancel();
    actor.await.unwrap();
}

#[tokio::test]
async fn reservation_mirror_stall_parks_input_not_the_actor() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
        let (updates, projection) = watch::channel(Projection::Loading);
        let (release, released) = tokio::sync::oneshot::channel();
        let source = org.clone();
        let worker = tokio::spawn(async move {
            released.await.unwrap();
            let _ = refresh(source, &updates).await;
        });
        let mirror = Mirror { org, projection, worker, open: true };
        let mock = MockTmuxClient::new();
        let (control, actor) = super::super::spawn_control_with_audit(
            Box::new(mock.clone()), crate::registry::spawn_registry(), mirror, cancel.clone(), |_, _| async { Ok(Vec::new()) });
        let c = control.clone();
        let mut send = Box::pin(async move { c.send("%1".into(), "after mirror".into()).await });
        std::future::poll_fn(|cx| { assert!(send.as_mut().poll(cx).is_pending()); Poll::Ready(()) }).await;
        let send = tokio::spawn(send);
        control.prepare_spawn(Some("%999".into()), Some("/private".into()), None, None).await.unwrap();
        mock.set_next_raw_output("ATM-PANE-v1\t%2\tprivate\t0\t123\t80\t24\t1\t0\t0\t1\t0\t0\n");
        mock.set_next_raw_output("p/b\n");
        control.run_reserved(ReservationRequest::new("p/b".parse().unwrap(), Some(PaneId::parse("%2").unwrap()), ReservationKind::Delivery, WaitPolicy::Wait, tokio::time::Instant::now() + Duration::from_secs(60)), |r| async move {
            r.paste(&PaneId::parse("%2")?, r.agent().clone(), "independent".into()).await
        }, |_, _| async { Ok::<_, ReservationError>(()) }).await.unwrap();
        assert!(!send.is_finished());
        assert!(mock.calls().iter().any(|c| matches!(c, MockCall::PasteText { pane, text } if pane == "%2" && text == "independent")));
        mock.set_next_raw_output("0 1");
        crate::control::legacy_survey_test::mock_shell(&mock, "%1");
        release.send(()).unwrap();
        assert_eq!(send.await.unwrap().unwrap(), "%1");
        cancel.cancel(); actor.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn reservation_last_caller_drop_still_drains_admitted_input_after_projection() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
        let (updates, projection) = watch::channel(Projection::Loading);
        let (release, released) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            released.await.unwrap();
            updates.send_replace(Projection::Ready {
                through: 0,
                state: Arc::new(PaneAdmissions::default()),
            });
            std::future::pending::<()>().await;
        });
        let mirror = Mirror {
            org,
            projection,
            worker,
            open: true,
        };
        let mock = MockTmuxClient::new();
        let (control, actor) = super::super::spawn_control_with_audit(
            Box::new(mock.clone()),
            crate::registry::spawn_registry(),
            mirror,
            CancellationToken::new(),
            |_, _| async { Ok(Vec::new()) },
        );
        let mut input = Box::pin(control.type_spawn_command("%1".into(), "once".into()));
        std::future::poll_fn(|cx| {
            assert!(input.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        control
            .prepare_spawn(Some("%999".into()), Some("/private".into()), None, None)
            .await
            .unwrap();
        drop(input);
        drop(control);
        // Publication follows caller EOF; neither is permission to discard the
        // already-admitted action. No external I/O or elapsed-time assumption.
        let _ = release.send(());
        actor.await.unwrap();
        assert_eq!(
            mock.calls()
                .iter()
                .filter(|call| matches!(call, MockCall::SendKeys { .. }))
                .count(),
            2
        );
        cancel.cancel();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reservation_mirror_never_authorizes_a_snapshot_with_an_old_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), cancel.clone()).await;
    let (updates, projection) = watch::channel(Projection::Ready {
        through: 0,
        state: Arc::new(PaneAdmissions::default()),
    });
    let worker = tokio::spawn(std::future::pending());
    let mirror = Mirror {
        org: org.clone(),
        projection,
        worker,
        open: true,
    };
    assert!(matches!(mirror.view(), View::Ready(_)));
    org.execute(
        atm_org::OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: "/private".into(),
            move_root: false,
        },
        chrono::Utc::now(),
    )
    .await
    .unwrap();
    assert!(matches!(mirror.view(), View::Loading));
    updates.send_replace(Projection::Ready {
        through: 1,
        state: Arc::new(org.pane_admissions().await.unwrap()),
    });
    assert!(matches!(mirror.view(), View::Ready(_)));
    updates.send_replace(Projection::Unavailable);
    assert!(matches!(mirror.view(), View::Unavailable));
    mirror.stop().await;
    cancel.cancel();
}

use super::*;
use atm_core::{AgentType, Model, SessionDomain};
use atm_org::OrgEvent;

// A cached row must not wake a later occupant of the same pane after its old
// route moved, excluded the row, or went Down. Unrelated rows stay cached.
#[test]
fn committed_route_install_prunes_moved_excluded_and_down_rows() {
    let now = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    let worker: AgentId = "demo/worker".parse().unwrap();
    let other: AgentId = "demo/other".parse().unwrap();
    let old = SessionId::new("old");
    let kept = SessionId::new("kept");
    let mut initial = OrgState::default();
    initial
        .apply(
            1,
            now,
            &OrgEvent::ProjectRegistered {
                project_id: worker.project.clone(),
                root: "/demo".into(),
            },
        )
        .unwrap();
    for (seq, id, pane, row) in [(2, &worker, "%1", &old), (3, &other, "%2", &kept)] {
        initial
            .apply(
                seq,
                now,
                &OrgEvent::AgentAdopted {
                    agent_id: id.clone(),
                    pane: pane.into(),
                    session_id: Some(row.clone()),
                },
            )
            .unwrap();
    }

    for (event, active) in [
        (
            OrgEvent::AgentPaneCreated {
                agent_id: worker.clone(),
                pane: "%3".into(),
            },
            true,
        ),
        (
            OrgEvent::AgentClearRequested {
                agent_id: worker.clone(),
            },
            true,
        ),
        (
            OrgEvent::AgentDown {
                agent_id: worker.clone(),
                reason: "fixture".into(),
            },
            false,
        ),
    ] {
        let mut routes = AgentRoutes::default();
        routes.refresh(&initial);
        for (id, pane, agent) in [(&old, "%1", &worker), (&kept, "%2", &other)] {
            let row = SessionView {
                id: id.clone(),
                tmux_pane: Some(pane.into()),
                harness: "pi".into(),
                ..Default::default()
            };
            assert_eq!(
                routes.affected(id, Some(&row)),
                BTreeSet::from([agent.clone()])
            );
        }
        assert_eq!(routes.rows.len(), 2);
        let mut state = initial.clone();
        state.apply(4, now, &event).unwrap();
        routes.install(project_routes(&state));
        assert_eq!(routes.agents.contains_key(&worker), active);
        assert_eq!(routes.rows, HashMap::from([(kept.clone(), "%2".into())]));
    }
}

// A failed committed refresh must not discard the last usable routes, and a
// subsequent ordinary registry wake must rebuild rather than route that wake.
#[tokio::test]
async fn failed_committed_route_refresh_rebuilds_on_next_registry_wake() {
    let mut rig = super::super::message_service_tests::Rig::seeded().await;
    let worker: AgentId = "demo/worker".parse().unwrap();
    let other: AgentId = "demo/other".parse().unwrap();
    let mut routes = AgentRoutes::default();
    routes.refresh(&rig.org.snapshot().await.unwrap());
    let stale = SessionView {
        id: "s1".into(),
        tmux_pane: Some("%1".into()),
        harness: "pi".into(),
        ..Default::default()
    };
    assert_eq!(
        routes.affected(&stale.id, Some(&stale)),
        BTreeSet::from([worker.clone()])
    );
    rig.run(OrgCommand::Down {
        agent_id: worker.clone(),
        reason: "fixture".into(),
    })
    .await;
    let (requests, receiver) = mpsc::channel(1);
    drop(receiver);
    let closed = OrgHandle {
        requests,
        ..rig.org.clone()
    };
    assert!(closed.status().is_ok());
    assert!(matches!(
        routes.refresh_committed(&closed).await,
        Err(OrgServiceError::Unavailable(reason)) if reason.starts_with("organisation queue:")
    ));
    assert!(routes.agents.contains_key(&worker));
    assert_eq!(routes.rows, HashMap::from([(stale.id, "%1".into())]));

    let rt = AgentRuntime {
        org: rig.org.clone(),
        registry: rig.rt.registry.clone(),
        control: rig.rt.control.clone(),
        screens: Arc::new(ScreenEpisodes::new(LIST_BUDGET)),
        baselines: Arc::default(),
        handover_waits: Arc::default(),
        proc: Arc::new(|_| panic!("route rebuild must not inspect a process")),
        spawn_env: Arc::new(|_| None),
        progress: broadcast::channel(1).0,
        revalidation_paused: Arc::default(),
    };
    let current = SessionId::new("current");
    let mut row = SessionDomain::new(current.clone(), AgentType::GeneralPurpose, Model::default());
    row.harness = Harness::Pi;
    row.tmux_pane = Some("%2".into());
    rt.registry.register(row).await.unwrap();
    let ids = routes
        .wake(
            &rt,
            Ok(SessionEvent::Removed {
                session_id: "unrelated".into(),
                reason: crate::registry::RemovalReason::Explicit,
            }),
        )
        .await
        .unwrap();
    assert_eq!(ids, BTreeSet::from([other]));
    assert!(!routes.dirty);
    assert_eq!(routes.rows, HashMap::from([(current, "%2".into())]));
    rig.cancel.cancel();
    timeout(LIST_BUDGET, &mut rig.task).await.unwrap().unwrap();
}

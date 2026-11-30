use super::*;
use crate::org::{message_inbox::address_for_pane, OrgHandle};
use atm_org::{Address, AgentId, Refusal};
use tokio_util::sync::CancellationToken;

#[test]
fn incarnation_requires_exact_live_target_and_complete_metadata() {
    let pane = PaneId::parse("%3").unwrap();
    let server = observed("%3\t100\t200\t725\n", &pane, 100).unwrap();
    assert_eq!(server.pid.get(), 200);
    assert_eq!(server.started.get(), 725);
    for output in [
        "",
        "%4\t100\t200\t725\n",
        "%3\t101\t200\t725\n",
        "%3\t100\t0\t725\n",
        "%3\t100\t200\t0\n",
        "%3\t100\t200\t\n",
        "%3\t100\t200\t725\textra\n",
        "%3\t100\t200\t725\n%3\t100\t201\t726\n",
    ] {
        assert_eq!(observed(output, &pane, 100), None, "{output:?}");
    }
}

#[tokio::test]
async fn a_replacement_pane_binding_without_incarnation_proof_keeps_denial() {
    let dir = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(dir.path().into(), stop.clone()).await;
    let now = Utc::now();
    let agent_id: AgentId = "p/seat".parse().unwrap();
    let adopt = || OrgCommand::Adopt {
        agent_id: agent_id.clone(),
        pane: "%1".into(),
        session_id: None,
    };
    let server = ReleaseServer {
        pid: 200.try_into().unwrap(),
        started: 725.try_into().unwrap(),
    };
    for command in [
        OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: "/p".into(),
            move_root: false,
        },
        adopt(),
        OrgCommand::ReleasePane {
            agent_id: agent_id.clone(),
            pane: "%1".into(),
            server: Some(server),
        },
        OrgCommand::Down {
            agent_id: agent_id.clone(),
            reason: "fixture release".into(),
        },
    ] {
        org.execute(command, now).await.unwrap();
    }
    let proof = |server| {
        OrgCommand::VerifyPaneRebind(atm_org::PaneRebind {
            agent_id: agent_id.clone(),
            pane: "%1".into(),
            server,
        })
    };
    // Even exact server evidence must not retire a mark with no committed binding.
    assert!(org.execute(proof(server), now).await.unwrap().is_empty());
    org.execute(adopt(), now).await.unwrap();
    let other = ReleaseServer {
        started: 726.try_into().unwrap(),
        ..server
    };
    assert!(org.execute(proof(other), now).await.unwrap().is_empty());
    let state = org.snapshot().await.unwrap();
    assert_eq!(state.agent_for_pane("%1").unwrap().id, agent_id);
    assert_eq!(
        address_for_pane(&state, Some("%1")),
        Err(Refusal::ReleasedPane)
    );
    assert_eq!(org.execute(proof(server), now).await.unwrap().len(), 1);
    let state = org.snapshot().await.unwrap();
    assert_eq!(
        address_for_pane(&state, Some("%1")),
        Ok(Address::Agent(agent_id.clone()))
    );

    // Reopen only the acknowledged disk prefix, without inheriting the writer's state.
    let restart = tempfile::tempdir().unwrap();
    let segment = "log/events/00000001.jsonl";
    std::fs::create_dir_all(restart.path().join("log/events")).unwrap();
    std::fs::copy(dir.path().join(segment), restart.path().join(segment)).unwrap();
    let replayed = crate::org::storage::open(restart.path().into())
        .await
        .unwrap();
    assert_eq!(
        address_for_pane(&replayed.state, Some("%1")),
        Ok(Address::Agent(agent_id))
    );
    stop.cancel();
}

#[tokio::test]
async fn journal_recovery_retires_only_the_exact_known_incarnation() {
    let source = tempfile::tempdir().unwrap();
    let stop = CancellationToken::new();
    let org = OrgHandle::open(source.path().into(), stop.clone()).await;
    let now = Utc::now();
    let old = ReleaseServer {
        pid: 200.try_into().unwrap(),
        started: 725.try_into().unwrap(),
    };
    let different = ReleaseServer {
        started: 726.try_into().unwrap(),
        ..old
    };
    org.execute(
        OrgCommand::RegisterProject {
            project_id: "p".parse().unwrap(),
            root: source.path().to_str().unwrap().into(),
            move_root: false,
        },
        now,
    )
    .await
    .unwrap();
    for (name, pane, server) in [
        ("old", "%1", Some(old)),
        ("later", "%2", Some(different)),
        ("ambiguous", "%3", None),
    ] {
        let id: AgentId = format!("p/{name}").parse().unwrap();
        org.execute(
            OrgCommand::Adopt {
                agent_id: id.clone(),
                pane: pane.into(),
                session_id: None,
            },
            now,
        )
        .await
        .unwrap();
        org.execute(
            OrgCommand::ReleasePane {
                agent_id: id.clone(),
                pane: pane.into(),
                server,
            },
            now,
        )
        .await
        .unwrap();
        if server.is_none() {
            // A retry of an uncertain release is not a committed rebind.
            org.execute(
                OrgCommand::ReleasePane {
                    agent_id: id.clone(),
                    pane: pane.into(),
                    server: Some(old),
                },
                now,
            )
            .await
            .unwrap();
        }
        org.execute(
            OrgCommand::Down {
                agent_id: id,
                reason: "test".into(),
            },
            now,
        )
        .await
        .unwrap();
    }
    org.execute(OrgCommand::RetirePaneServer(old), now)
        .await
        .unwrap();

    // Copy the acknowledged journal; begin again with a new writer and no
    // inherited state, subscriptions, or shared writer lock.
    let restart = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(restart.path().join("log/events")).unwrap();
    let segment = "log/events/00000001.jsonl";
    std::fs::copy(source.path().join(segment), restart.path().join(segment)).unwrap();
    stop.cancel();
    let restarted = CancellationToken::new();
    let reloaded = OrgHandle::open(restart.path().into(), restarted.clone()).await;
    let state = reloaded.snapshot().await.unwrap();
    assert_eq!(
        address_for_pane(&state, Some("%1")).unwrap(),
        Address::Owner
    );
    for pane in ["%2", "%3"] {
        assert!(
            matches!(
                address_for_pane(&state, Some(pane)),
                Err(Refusal::ReleasedPane)
            ),
            "{pane}"
        );
    }
    restarted.cancel();
}

use super::*;
use crate::server::methods::{
    self, CallContext, CallerId, CallerPane, MethodRouter, MethodServices,
};
use atm_org::{PeerBound, PeerSeats, RoleSpec, SeatEntry};
use serde_json::{json, Value};

pub(crate) struct Rig {
    pub(crate) org: OrgHandle,
    _dir: tempfile::TempDir,
    _cancel: tokio_util::sync::DropGuard,
}

impl Rig {
    pub(crate) async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let org = OrgHandle::open(dir.path().to_owned(), cancel.clone()).await;
        let rig = Self {
            org,
            _dir: dir,
            _cancel: cancel.drop_guard(),
        };
        for project in ["same", "other"] {
            rig.write(OrgCommand::RegisterProject {
                project_id: project.parse().unwrap(),
                root: format!("/{project}"),
                move_root: false,
            })
            .await;
        }
        rig
    }

    pub(crate) async fn write(&self, command: OrgCommand) {
        self.org.execute(command, Utc::now()).await.unwrap();
    }

    pub(crate) async fn seat(&self, id: &str) {
        let agent_id: AgentId = id.parse().unwrap();
        let role = serde_json::from_value::<RoleSpec>(json!({
            "name": agent_id.name, "harness":"pi", "instructions":""
        }))
        .unwrap();
        self.write(OrgCommand::Up { agent_id, role }).await;
    }

    pub(crate) async fn incarnation(&self) {
        self.write(OrgCommand::SetJournalIncarnation(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap(),
        ))
        .await;
    }

    #[cfg(all(target_os = "linux", feature = "peer-directory"))]
    pub(crate) async fn reopen(&mut self) {
        let old = std::mem::replace(&mut self.org, OrgHandle::disabled("reopening"));
        let mut closed = old.committed.subscribe();
        drop(old);
        let cancel = CancellationToken::new();
        drop(std::mem::replace(
            &mut self._cancel,
            cancel.clone().drop_guard(),
        ));
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_secs(60), closed.recv())
                .await
                .unwrap(),
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ));
        self.org = OrgHandle::open(self._dir.path().to_owned(), cancel).await;
    }

    pub(crate) async fn bind(&self) {
        self.incarnation().await;
        self.write(OrgCommand::BindPeer(PeerBound {
            host: "beta".parse().unwrap(),
            incarnation: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".parse().unwrap(),
        }))
        .await;
    }

    pub(crate) async fn install(&self, entries: &[(&str, u64)]) {
        self.write(OrgCommand::InstallPeerSeats(PeerSeats {
            incarnation: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".parse().unwrap(),
            version: entries.last().map_or(0, |entry| entry.1),
            entries: entries
                .iter()
                .map(|(name, number)| SeatEntry {
                    name: name.parse().unwrap(),
                    number: *number,
                })
                .collect(),
        }))
        .await;
    }

    pub(crate) fn router(&self) -> MethodRouter {
        router(self.org.clone())
    }
}

fn router(org: OrgHandle) -> MethodRouter {
    let mut services = MethodServices::new(crate::registry::spawn_registry());
    services.org = org;
    methods::router(services).unwrap()
}

fn context(from_pane: Option<&str>) -> CallContext {
    CallContext {
        client_id: CallerId("not-an-authority".into()),
        from_pane: from_pane.map(|pane| CallerPane(pane.into())),
    }
}

pub(crate) async fn expect(router: &MethodRouter, name: &str, status: &str) {
    assert_eq!(
        router
            .call(context(None), "agent.find", json!({"name":name}))
            .await
            .unwrap(),
        json!({"status":status}),
        "{name}"
    );
}

#[tokio::test]
async fn registration_lookup_status_table() {
    let rig = Rig::new().await;
    rig.seat("same/worker").await;
    rig.write(OrgCommand::Down {
        agent_id: "same/worker".parse().unwrap(),
        reason: "fixture".into(),
    })
    .await;
    rig.seat("other/missing").await;
    let router = rig.router();
    expect(&router, "same/worker", "found").await;
    expect(&router, "same/missing", "not_found").await;
    let before = rig.org.status().unwrap();
    expect(&router, "other/missing", "found").await;
    assert_eq!(rig.org.status().unwrap(), before);
    rig.incarnation().await;
    expect(&router, "same/worker", "unavailable").await;
    rig.bind().await;
    expect(&router, "same/worker", "unavailable").await;
    expect(&router, "same/remote", "unavailable").await;
    rig.install(&[("same/worker", 8), ("same/remote", 9)]).await;
    expect(&router, "same/worker", "ambiguous").await;
    expect(&router, "same/remote", "unavailable").await;
    expect(&router, "same/missing", "unavailable").await;
}

#[cfg(not(all(target_os = "linux", feature = "peer-directory")))]
#[tokio::test]
async fn find_without_peer_support_honors_explicit_peer_request() {
    let rig = Rig::new().await;
    rig.seat("same/worker").await;
    let mut services = MethodServices::new(crate::registry::spawn_registry());
    services.org = rig.org.clone();
    let now = Utc::now();
    let routes = super::channel_route::RouteHandle::new(
        rig.org.clone(),
        Default::default(),
        super::messages::MessageClock::new(tokio::time::Instant::now(), now),
        now,
    );
    // The kit alone pins server/mod.rs's ATM_PEER_CONFIG environment read.
    let router = methods::router_with_routes(services, routes, None, true).unwrap();
    expect(&router, "same/worker", "unavailable").await;
    expect(&router, "same/missing", "unavailable").await;
}

#[tokio::test]
async fn bad_find_params_do_not_query() {
    let router = router(OrgHandle::disabled("private /some/config"));
    for params in [
        Value::Null,
        json!({}),
        json!(false),
        json!({"name":7}),
        json!({"name":"worker"}),
        json!({"name":"same/worker","extra":false}),
        json!({"name":"same/owner"}),
        json!({"name":"same/worker/child"}),
    ] {
        assert_eq!(
            router
                .call(context(None), "agent.find", params)
                .await
                .unwrap_err()
                .0
                .code,
            "invalid_params"
        );
    }
    expect(&router, "same/worker", "unavailable").await;
}

#[tokio::test]
async fn out_of_scope_peer_claim_is_indistinguishable() {
    let rig = Rig::new().await;
    rig.seat("other/worker").await;
    let router = rig.router();
    assert_eq!(
        router
            .call(
                context(Some("%11")),
                "agent.find",
                json!({"name":"other/worker"})
            )
            .await
            .unwrap(),
        json!({"status":"found"})
    );
    rig.bind().await;
    rig.install(&[("hidden/private", 8)]).await;
    let mut router = MethodRouter::default();
    agent_find::register(
        &mut router,
        rig.org.clone(),
        agent_find::FindCoverage::PeerRequested(Some(Arc::new(|_| true))),
    )
    .unwrap();
    expect(&router, "other/missing", "not_found").await;
    for name in ["hidden/private", "hidden/missing"] {
        assert_eq!(
            router
                .call(context(Some("%11")), "agent.find", json!({"name":name}))
                .await
                .unwrap(),
            json!({"status":"unavailable"})
        );
    }
}

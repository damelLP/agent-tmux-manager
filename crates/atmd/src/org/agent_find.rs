//! An exact registration read, not proof of ownership, activity or reachability.

use std::{sync::Arc, time::Duration};

use atm_org::{AgentId, OrgState};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{InstalledPeerVersion, OrgHandle};
use crate::{
    eventlog::OrgSequence,
    server::methods::{parse_params, MethodError, MethodRouter},
};

pub(crate) const MAX_SEATS: usize = 512;

pub(crate) fn sendable(count: usize, version: u64) -> bool {
    count <= MAX_SEATS && version <= OrgSequence::MAX
}

pub(crate) type FindLease = Arc<dyn Fn(&InstalledPeerVersion) -> bool + Send + Sync>;

#[derive(Clone)]
pub(crate) enum FindCoverage {
    SingleHostCandidate,
    PeerRequested(Option<FindLease>),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FindStatus {
    Found,
    NotFound,
    Ambiguous,
    Unavailable,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindParams {
    name: AgentId,
}

fn classify(visible: bool, local: bool, remote: bool, complete: bool) -> FindStatus {
    match (visible, local, remote, complete) {
        (false, ..) => FindStatus::Unavailable,
        (true, true, true, _) => FindStatus::Ambiguous,
        (true, _, _, false) => FindStatus::Unavailable,
        (true, false, false, true) => FindStatus::NotFound,
        (true, _, _, true) => FindStatus::Found,
    }
}

pub(super) fn read(state: &OrgState, name: &AgentId, coverage: &FindCoverage) -> FindStatus {
    // Use the local directory's project scope, not the raw peer diagnostic's.
    if state.project(&name.project).is_none() {
        return classify(false, false, false, false);
    }
    let local = state.agent(name).is_some();
    let installed = state.installed_peer_seats();
    let remote = installed.is_some_and(|list| list.entries.iter().any(|entry| &entry.name == name));
    if local && remote {
        return classify(true, local, remote, false);
    }
    let complete = match coverage {
        FindCoverage::SingleHostCandidate => {
            state.incarnation().is_none() && state.bound_peer().is_none() && installed.is_none()
        }
        FindCoverage::PeerRequested(Some(lease)) => installed.is_some_and(|list| {
            let mut count = 0;
            let mut version = 0;
            for (_, number) in state.own_seat_entries().take(MAX_SEATS + 1) {
                count += 1;
                version = number;
            }
            // The actor owns the installed head while checking the worker's
            // in-memory lease. No install can interleave with this comparison.
            sendable(count, version) && lease(&(list.incarnation.clone(), list.version))
        }),
        FindCoverage::PeerRequested(None) => false,
    };
    classify(true, local, remote, complete)
}

pub(crate) fn register(
    router: &mut MethodRouter,
    org: OrgHandle,
    coverage: FindCoverage,
) -> Result<(), MethodError> {
    router.register("agent.find", Duration::from_secs(6), move |_, params| {
        let org = org.clone();
        let coverage = coverage.clone();
        async move {
            let FindParams { name } = parse_params(params)?;
            let status = org
                .find_registration(name, coverage)
                .await
                .unwrap_or(FindStatus::Unavailable);
            Ok(json!({"status": status}))
        }
    })
}

//! Fresh seat restarts, at a turn boundary or after daemon startup. Unlike rollover they read seat.toml again.

use super::{
    agent, available_harness, health, internal, invalid_params, not_found, refused, route, seat,
    start, stop, Caller, Daemon,
};
use crate::{
    harness,
    seats::{SeatError, SeatStore},
};
use atm_core::{
    address::Address,
    id::{AgentId, SeatName},
    limits::TICK,
    registry::Record,
    seat::SeatConfig,
};
use atm_protocol::{code, RestartParams, RestartResult, WireError};
use std::collections::HashSet;
use std::sync::{mpsc, Arc};
use std::thread;

const FRESH: &str = "Fresh start: read your handover and carry on.";
const AFTER_RELOAD: &str = "Fresh start after atmd restarted: read your handover and carry on.";

pub(super) fn restart(
    d: &Arc<Daemon>,
    caller: &Caller,
    p: RestartParams,
) -> Result<RestartResult, WireError> {
    let id: AgentId = match p.id {
        Some(id) => id
            .parse()
            .map_err(|_| not_found(format!("no agent '{id}'")))?,
        None => match caller {
            Caller::Agent(record, _) => record.id.clone(),
            Caller::Person(_) => {
                return Err(invalid_params("name the seat to restart: atm restart NAME"))
            }
        },
    };
    let _claim = d
        .claim(&id)
        .ok_or_else(|| WireError::new(code::CONFLICT, format!("{id} is busy")))?;
    let record = d
        .registry()
        .get(&id)
        .map_err(internal)?
        .ok_or_else(|| not_found(format!("no agent '{id}'")))?;
    caller.authorize_restart(d, &record)?;
    if record.seat.is_none() {
        return Err(refused(format!("{id} has no seat.toml to restart from")));
    }
    check_harness(&record.harness)?;
    let run = d
        .router()
        .agent(id.as_str())
        .filter(|run| run.run() == record.launcher && !run.gone())
        .ok_or_else(|| {
            refused(format!(
                "cannot restart {id}: it has no running delivery worker; use atm stop and atm start --seat"
            ))
        })?;
    let for_agent = matches!(caller, Caller::Agent(..));
    checked_config(d, &record, for_agent)?;
    let (ready, wait) = mpsc::channel();
    run.prepare_restart(&id, ready)?;

    // Do not hold the name through the turn. A stop can supersede the restart and seat.toml can still change.
    // The worker signals after routing its final text, and must not join its own thread during stop.
    let daemon = Arc::clone(d);
    let worker = run.clone();
    let requester = caller.address();
    if let Err(error) = thread::Builder::new().spawn(move || {
        let result = wait
            .recv()
            .map_err(|_| refused("its delivery worker ended before the restart"))
            .and_then(|()| replace(&daemon, &record, for_agent));
        worker.finish_restart();
        match result {
            Ok(()) => eprintln!("atmd: restarted {}", record.id),
            Err(error) => {
                notice(
                    &daemon,
                    requester,
                    format!("Could not restart {}: {}", record.id, error.message),
                );
            }
        }
    }) {
        run.finish_restart();
        return Err(internal(error));
    }
    Ok(RestartResult { id: id.to_string() })
}

fn replace(d: &Arc<Daemon>, old: &Record, for_agent: bool) -> Result<(), WireError> {
    let id = &old.id;
    let _claim = loop {
        if let Some(claim) = d.claim(id) {
            break claim;
        }
        thread::sleep(TICK);
    };
    let record = d
        .registry()
        .get(id)
        .map_err(internal)?
        .filter(|record| record.launcher == old.launcher)
        .ok_or_else(|| refused("its run changed before the restart"))?;
    // Reload once the turn ends, but validate the new harness before we stop anything. Start uses this exact
    // configuration, even if seat.toml is edited by hand while the old process is stopping.
    let cfg = checked_config(d, &record, for_agent)?;
    let outcome = stop::stop_claimed(d, &record)?;
    if outcome.lock_killed {
        return Err(refused(
            "a read-only box lock detached; inspect the replaced file before starting again",
        ));
    }
    start::restart_claimed(d, &record, cfg).map_err(|error| {
        match record.seat.as_ref().filter(|_| for_agent) {
            Some(name) => {
                seat::logged_refusal(name, error.message, start::BACKGROUND_START_REFUSAL)
            }
            None => error,
        }
    })?;
    notice(d, Address::Agent(id.to_string()), FRESH.into());
    Ok(())
}

/// Deferred until boot recovery has given the lead a chance to start.
pub(super) struct BootFailure {
    id: AgentId,
    seat: SeatName,
    observed: u64,
    lead: Option<AgentId>,
    body: String,
}

pub(super) fn report_boot_failures(d: &Arc<Daemon>, failures: Vec<BootFailure>) {
    let failed: HashSet<_> = failures.iter().map(|failure| failure.id.clone()).collect();
    for failure in failures {
        let noticed = failure
            .lead
            .filter(|lead| !failed.contains(lead))
            .is_some_and(|lead| notice(d, Address::Agent(lead.to_string()), failure.body));
        if !noticed {
            health::record_stop(d, Some(&failure.seat), failure.observed);
        }
    }
}

/// The watcher has cleaned up the dead run and still holds the name. No turn boundary to wait for.
pub(super) fn after_reload(d: &Arc<Daemon>, record: &Record, observed: u64) -> Option<BootFailure> {
    let name = record.seat.as_ref()?;
    let store = SeatStore::new(d.config().paths.clone());
    let (result, lead) = match store.load_config(name) {
        Ok(cfg) => {
            let lead = cfg.lead.clone();
            (start::restart_claimed(d, record, cfg), lead)
        }
        Err(error) => {
            // TOML diagnostics can quote settings that should not go into logs or messages.
            let error = match error {
                SeatError::ConfigToml { error, .. } => {
                    let where_ = error
                        .span()
                        .map(|span| format!(" at byte {}", span.start + 1))
                        .unwrap_or_default();
                    invalid_params(format!(
                        "invalid seat config: cannot read seat.toml{where_}"
                    ))
                }
                error => seat::seat_error(error),
            };
            (Err(error), store.load_lead(name))
        }
    };
    match result {
        Ok(()) => {
            eprintln!("atmd: started {name} again after restart");
            notice(
                d,
                Address::Agent(record.id.to_string()),
                AFTER_RELOAD.into(),
            );
            None
        }
        Err(error) if error.code == code::CONFLICT => None,
        Err(error) => {
            let reason = error
                .message
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ");
            let prefix = format!("Could not start {name} again after atmd restarted");
            eprintln!("atmd: {prefix}: {reason}");
            Some(BootFailure {
                id: record.id.clone(),
                seat: name.clone(),
                observed,
                lead,
                body: format!("{prefix}: {}", start::BACKGROUND_START_REFUSAL),
            })
        }
    }
}

fn checked_config(d: &Daemon, record: &Record, for_agent: bool) -> Result<SeatConfig, WireError> {
    let name = record
        .seat
        .as_ref()
        .ok_or_else(|| refused("only a seat can restart"))?;
    let cfg = SeatStore::new(d.config().paths.clone())
        .load_config(name)
        .map_err(|error| {
            if for_agent {
                seat::agent_store_error(name, error)
            } else {
                seat::seat_error(error)
            }
        })?;
    check_harness(cfg.harness.as_deref().unwrap_or("claude"))?;
    Ok(cfg)
}

fn check_harness(name: &str) -> Result<(), WireError> {
    let harness = available_harness(name)?;
    if harness::dialect(harness).is_none() {
        return Err(refused(format!(
            "restart is not available for {} seats yet; use atm stop and atm start --seat",
            harness.id()
        )));
    }
    Ok(())
}

fn notice(d: &Arc<Daemon>, to: Address, body: String) -> bool {
    let message = agent::FiringNotice {
        to,
        reply_to: None,
        body,
    };
    match agent::tell_owed(
        &route::ctx(d),
        &Address::Agent(super::DAEMON_SENDER.into()),
        message,
    ) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("atmd: restart notice: {error}");
            false
        }
    }
}

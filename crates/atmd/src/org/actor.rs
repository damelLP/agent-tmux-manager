//! One decision and its complete append/apply sequence at a time, not a transaction.
//!
//! Known limit (crrv-B L4): TimeoutBeforeHandover on a later append leaves an
//! applied, published prefix and a healthy actor; it does not resume the suffix.
//! Retrying an already accepted verdict is a no-op, so its review can remain
//! Submitted. Startup repairs missing accepted-task costs only, not the missing
//! review verdict or notifications. Prefix recovery needs a separate design.

#[cfg(test)]
#[path = "actor_tests.rs"]
mod tests;

use std::{collections::VecDeque, future::Future, sync::Arc};

use atm_org::{AgentStatus, ChannelCommand, OrgCommand, OrgEvent, OrgState};
use chrono::{DateTime, Utc};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::{Health, OrgServiceError, PaneAdmission, Request, TaskCommit};
use crate::eventlog::{Envelope, EventLogError, OrgSequence};

#[cfg(test)]
tokio::task_local! {
    // Scoped to one writer future; no observation in other actors.
    pub(super) static SNAPSHOT_CLONES: Arc<std::sync::atomic::AtomicUsize>;
}

#[cfg(test)]
fn observed_snapshot_clone() {
    let _ = SNAPSHOT_CLONES.try_with(|count| {
        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

pub(super) async fn run<F, Fut>(
    mut state: OrgState,
    mut requests: mpsc::Receiver<Request>,
    health: watch::Sender<Health>,
    publication: broadcast::Sender<Arc<Envelope>>,
    cancel: CancellationToken,
    mut append: F,
) where
    F: FnMut(Envelope) -> Fut,
    Fut: Future<Output = Result<u64, EventLogError>>,
{
    // Recover a verdict/cost prefix before serving any snapshot or mutation.
    for (command, at) in super::cost::missing(&state) {
        if let Err(error) = execute(
            &mut state,
            &command,
            at,
            Execution::default(),
            &health,
            &publication,
            &mut append,
        )
        .await
        {
            tracing::warn!(%error, "Accepted task cost repair incomplete");
            if health.borrow().is_err() {
                return;
            }
        }
    }
    loop {
        let request = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            request = requests.recv() => match request {
                Some(request) => request,
                None => break,
            },
        };
        match request {
            Request::AccountingAck(reply) => {
                let _ = reply.send(());
            }
            Request::HealthyFence(reply) => {
                let _ = reply.send(health.borrow().is_ok());
            }
            Request::NoticeBatch {
                after,
                limit,
                reply,
            } => {
                if !reply.is_closed() {
                    let entries = state
                        .owed_notices(None, after)
                        .take(limit)
                        .map(
                            |(key, _, by, slot, trusted)| super::task_notice_recovery::Entry {
                                key,
                                by: by.clone(),
                                slot: slot.clone(),
                                trusted,
                            },
                        )
                        .collect();
                    let _ = reply.send(entries);
                }
            }
            Request::Snapshot(reply) => {
                let snapshot = state.clone();
                #[cfg(test)]
                observed_snapshot_clone();
                let _ = reply.send(snapshot);
            }
            Request::RouteEntries(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(super::agents::project_routes(&state));
                }
            }
            Request::FindRegistration(name, coverage, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(super::agent_find::read(&state, &name, &coverage));
                }
            }
            Request::ReleaseServers(reply) => {
                if !reply.is_closed() {
                    let _ =
                        reply.send(state.released_panes().values().copied().flatten().collect());
                }
            }
            #[cfg(all(target_os = "linux", feature = "peer-directory"))]
            Request::PeerDiagnostic(limit, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(super::PeerDiagnostic {
                        names: state
                            .agents()
                            .take(limit)
                            .map(|agent| agent.id.clone())
                            .collect(),
                        installed: state
                            .installed_peer_seats()
                            .map(|list| (list.incarnation.clone(), list.version)),
                    });
                }
            }
            #[cfg(all(target_os = "linux", feature = "peer-directory"))]
            Request::OwnPeerSeats(limit, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(
                        state
                            .own_seat_entries()
                            .take(limit)
                            .map(|(name, number)| atm_org::SeatEntry {
                                name: name.clone(),
                                number,
                            })
                            .collect(),
                    );
                }
            }
            #[cfg(all(target_os = "linux", feature = "peer-directory"))]
            Request::PeerHello(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send((
                        state.incarnation().cloned(),
                        state.installed_peer_seats().cloned(),
                    ));
                }
            }
            #[cfg(all(target_os = "linux", feature = "peer-directory"))]
            Request::PeerSeat(pane, id, reply) => {
                if state.pane_is_released(&pane) {
                    let _ = reply.send(None);
                    continue;
                }
                if !reply.is_closed() {
                    let seat = state.agent_for_pane(&pane).and_then(|agent| {
                        let origin = if let Some(id) = id {
                            let inbox = state.message(&id)?;
                            if inbox.content.to != atm_org::Address::Agent(agent.id.clone()) {
                                return None;
                            }
                            Some(inbox.origin.clone()?)
                        } else {
                            None
                        };
                        Some((agent.id.clone(), origin))
                    });
                    let _ = reply.send(seat);
                }
            }
            #[cfg(all(target_os = "linux", feature = "peer-directory"))]
            Request::ReceivePeer(note, reply) => {
                use atm_org::{Address, MessageId};
                let result = if let Some(prior) = state.peer_message(&note.origin) {
                    // Exact replay keeps the existing local inbox ID and wake.
                    Ok((prior.origin.as_ref() == Some(&note.origin)
                        && prior.content.to == Address::Agent(note.to)
                        && prior.content.body == note.body)
                        .then_some(prior.id))
                } else if note.origin.id == 0
                    || note.body.trim().is_empty()
                    || state.agent(&note.to).is_none()
                {
                    Ok(None)
                } else {
                    append_apply(
                        &mut state,
                        &OrgEvent::PeerMessageReceived(note),
                        Utc::now(),
                        &health,
                        &mut append,
                    )
                    .await
                    .map(|envelope| {
                        let id = MessageId::new(envelope.seq);
                        publish(&envelope, &health, &publication);
                        Some(id)
                    })
                };
                let failed = health.borrow().is_err();
                let _ = reply.send(result);
                if failed {
                    return;
                }
            }
            Request::SnapshotAt(reply) => {
                let snapshot = health
                    .borrow()
                    .clone()
                    .map(|seq| {
                        let snapshot = (state.clone(), seq);
                        #[cfg(test)]
                        observed_snapshot_clone();
                        snapshot
                    })
                    .map_err(OrgServiceError::Unavailable);
                let _ = reply.send(snapshot);
            }
            Request::RecipientAt(agent, reply) => {
                if !reply.is_closed() {
                    let facts = health
                        .borrow()
                        .clone()
                        .map(|seq| (super::agents::RecipientFacts::read(&state, &agent), seq))
                        .map_err(OrgServiceError::Unavailable);
                    let _ = reply.send(facts);
                }
            }
            Request::PaneAdmissions(reply) => {
                if !reply.is_closed() {
                    let panes = state
                        .agents()
                        .filter_map(|agent| {
                            Some((
                                agent.pane.clone()?,
                                PaneAdmission {
                                    clearing_agent: (agent.status == AgentStatus::Clearing)
                                        .then(|| agent.id.clone()),
                                    excluded_session_id: agent.excluded_session_id.clone(),
                                },
                            ))
                        })
                        .collect();
                    let _ = reply.send(panes);
                }
            }
            Request::ReportSnapshot(reply) => {
                if let Ok(seq) = health.borrow().as_ref() {
                    let snapshot = (*seq, state.clone());
                    #[cfg(test)]
                    observed_snapshot_clone();
                    let _ = reply.send(snapshot);
                }
            }
            Request::QueueSave(note, session, reply) => {
                let ready = matches!(&note.to, atm_org::Address::Agent(id) if super::agent_handover::ready_in(&state, id, &session));
                if !ready {
                    let _ = reply.send(Ok(None));
                    continue;
                }
                let result = execute(
                    &mut state,
                    &OrgCommand::SendMessage(*note),
                    Utc::now(),
                    Execution::default(),
                    &health,
                    &publication,
                    &mut append,
                )
                .await;
                let _ = reply.send(result.map(Some));
                if health.borrow().is_err() {
                    return;
                }
            }
            Request::Execute {
                command,
                now,
                caller_pane,
                stamp_notices,
                reply,
            } => {
                let before = match command.as_ref() {
                    OrgCommand::Task(command) => {
                        super::tasks::target(command).and_then(|id| state.task(&id).cloned())
                    }
                    _ => None,
                };
                let result = execute(
                    &mut state,
                    &command,
                    now,
                    Execution {
                        caller_pane: caller_pane.as_deref(),
                        stamp: stamp_notices.then_some(before.as_ref()),
                    },
                    &health,
                    &publication,
                    &mut append,
                )
                .await;
                let failed = health.borrow().is_err();
                let _ = reply.send(result.map(|events| TaskCommit { events, before }));
                if failed {
                    // Dropping the queue resolves pending callers without ever
                    // deciding another command against an uncertain state.
                    return;
                }
            }
        }
    }
    let _ = health.send_replace(Err("organisation actor stopped".into()));
}

#[derive(Default)]
struct Execution<'a> {
    caller_pane: Option<&'a str>,
    // The outer flag is an opt-in; the inner value is the task before-image.
    stamp: Option<Option<&'a atm_org::Task>>,
}

async fn execute<F, Fut>(
    state: &mut OrgState,
    command: &OrgCommand,
    now: DateTime<Utc>,
    Execution { caller_pane, stamp }: Execution<'_>,
    health: &watch::Sender<Health>,
    publication: &broadcast::Sender<Arc<Envelope>>,
    append: &mut F,
) -> Result<Vec<Envelope>, OrgServiceError>
where
    F: FnMut(Envelope) -> Fut,
    Fut: Future<Output = Result<u64, EventLogError>>,
{
    // Recheck queued caller authority against the sole writer's state.
    let by = super::message_inbox::address_for_pane(state, caller_pane)?;
    // Bind against current actor state, not the observer's startup snapshot.
    let bound;
    let command = if let OrgCommand::RecordSummary(summary) = command {
        let mut summary = summary.clone();
        summary.agent_id = summary
            .pane
            .as_deref()
            .and_then(|pane| state.agent_for_pane(pane))
            .map(|agent| agent.id.clone())
            .or(summary.agent_id);
        bound = OrgCommand::RecordSummary(summary);
        &bound
    } else if let OrgCommand::Channel(ChannelCommand::Mutate { post, change, .. }) = command {
        // Resolve on the writer, so a queued mutation cannot use a former
        // binding sampled before a lifecycle change.
        bound = OrgCommand::Channel(ChannelCommand::Mutate {
            post: *post,
            actor: by,
            change: change.clone(),
        });
        &bound
    } else {
        command
    };
    let mut events: VecDeque<_> = state.decide(command, now)?.into();
    let mut committed = Vec::with_capacity(events.len());
    while let Some(mut event) = events.pop_front() {
        let failures = super::agent_handover::stale_save_failures(state, &event, now);
        if !failures.is_empty() {
            // No bind can commit ahead of its failures, even across a crash.
            events.push_front(event);
            for failure in failures.into_iter().rev() {
                events.push_front(failure);
            }
            continue;
        }
        let stamp = stamp
            .filter(|_| committed.is_empty())
            .map(|before| super::tasks::stamp_notice_slots(state, &mut event, before, now));
        if let atm_org::OrgEvent::DecisionResolved(answer)
        | atm_org::OrgEvent::DecisionOverruled(answer) = &mut event
        {
            answer.caller_pane = caller_pane.map(str::to_owned);
        }
        let envelope = append_apply(state, &event, now, health, append).await?;
        match stamp {
            Some(Ok(skipped)) => {
                for (ordinal, purpose, bytes) in skipped {
                    tracing::warn!(
                        fact = envelope.seq,
                        ordinal,
                        purpose,
                        bytes,
                        "Task notice stamp exceeds body bound"
                    );
                }
            }
            Some(Err(_)) => {
                tracing::warn!(fact = envelope.seq, kind = %envelope.kind, "Could not stamp task notices")
            }
            None => {}
        }
        if let Some(record) = super::cost::after_event(state, &event) {
            events.push_front(record);
        }
        publish(&envelope, health, publication);
        committed.push(envelope);
    }
    Ok(committed)
}

async fn append_apply<F, Fut>(
    state: &mut OrgState,
    event: &OrgEvent,
    now: DateTime<Utc>,
    health: &watch::Sender<Health>,
    append: &mut F,
) -> Result<Envelope, OrgServiceError>
where
    F: FnMut(Envelope) -> Fut,
    Fut: Future<Output = Result<u64, EventLogError>>,
{
    let mut envelope = Envelope {
        seq: 0, // Assigned by the log, never predicted by a command caller.
        ts: now,
        kind: event.kind().into(),
        body: event.to_body(),
    };
    envelope.seq = match append(envelope.clone()).await {
        Ok(seq) => seq,
        Err(EventLogError::TimeoutBeforeHandover) => return Err(OrgServiceError::Timeout),
        Err(EventLogError::SequenceExhausted)
            if matches!(*health.borrow(), Ok(OrgSequence::MAX)) =>
        {
            // The write never started. Reads of the last safe head remain valid.
            return Err(OrgServiceError::JournalExhausted);
        }
        Err(error) => {
            // Unknown outcomes invalidate the in-memory fold.
            let reason = error.to_string();
            let _ = health.send_replace(Err(reason.clone()));
            tracing::warn!(%error, "Organisation writer disabled until restart");
            return Err(OrgServiceError::Unavailable(reason));
        }
    };
    if let Err(error) = state.apply(envelope.seq, now, event) {
        let reason = format!("apply at sequence {}: {error}", envelope.seq);
        let _ = health.send_replace(Err(reason.clone()));
        return Err(OrgServiceError::Unavailable(reason));
    }
    Ok(envelope)
}

fn publish(
    envelope: &Envelope,
    health: &watch::Sender<Health>,
    publication: &broadcast::Sender<Arc<Envelope>>,
) {
    // Publish only applied records; subscribing first makes replay/live gapless.
    let _ = health.send_replace(Ok(envelope.seq));
    let _ = publication.send(Arc::new(envelope.clone()));
}

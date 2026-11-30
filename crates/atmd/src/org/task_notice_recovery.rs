//! One listener-ready task notice pass. Only a proved actor settlement can
//! release marked dispatches; timing out a waiter never retracts its command.
use super::{
    tasks::{send_notice, TaskError},
    OrgHandle, OrgServiceError, Request,
};
use atm_org::{Address, MessageContent, NoticeKey, OrgCommand, OwedNotice};
use chrono::{DateTime, Utc};
use std::time::Duration;
use tokio::{
    sync::oneshot,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

const WORK: Duration = Duration::from_secs(25);
const TOTAL: Duration = Duration::from_secs(30);
const BATCH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    Pending,
    Finished,
    Incomplete,
    Unavailable,
    Cancelled,
}
impl Pass {
    pub(crate) fn admits(self) -> bool {
        matches!(self, Self::Finished | Self::Incomplete)
    }
}

pub(super) struct Entry {
    pub(super) key: NoticeKey,
    pub(super) by: Address,
    pub(super) slot: OwedNotice,
    pub(super) trusted: bool,
}

#[derive(Default)]
struct Counts {
    paid: u64,
    refused: u64,
    unknown: u64,
    untrusted: u64,
}

pub(super) struct Work {
    end: Instant,
    // None before the first successful queue submission; otherwise true only
    // after a conclusive receipt for the *last* admitted phase.
    last_settled: Option<bool>,
}

impl Work {
    fn new(end: Instant) -> Self {
        Self {
            end,
            last_settled: None,
        }
    }

    async fn receive<T>(
        &mut self,
        org: &OrgHandle,
        wait: Duration,
        request: impl FnOnce(oneshot::Sender<T>) -> Request,
    ) -> Result<T, OrgServiceError> {
        let now = Instant::now();
        if now >= self.end {
            return Err(OrgServiceError::Timeout);
        }
        let deadline = self.end.min(now + wait);
        let (reply, response) = oneshot::channel();
        let command = request(reply);
        if Instant::now() >= deadline {
            return Err(OrgServiceError::Timeout);
        }
        org.submit(command)?;
        self.last_settled = Some(false);
        let receipt = timeout_at(deadline, response)
            .await
            .map_err(|_| OrgServiceError::Timeout)?
            .map_err(|_| org.closed_error())?;
        if Instant::now() >= deadline {
            return Err(OrgServiceError::Timeout);
        }
        self.last_settled = Some(true);
        Ok(receipt)
    }

    async fn settle(&self, org: &OrgHandle, deadline: Instant) -> bool {
        if Instant::now() >= deadline {
            return false;
        }
        if self.last_settled == Some(false) {
            // The admitted command remains queued after a lost/timed-out
            // receiver. This same-actor FIFO ack must be admitted after it.
            let (reply, response) = oneshot::channel();
            if Instant::now() >= deadline || org.submit(Request::HealthyFence(reply)).is_err() {
                return false;
            }
            if !matches!(timeout_at(deadline, response).await, Ok(Ok(true))) {
                return false;
            }
        }
        Instant::now() < deadline && org.status().is_ok()
    }
}

/// Preserve the sender's existing timeouts for live sends; only the startup
/// caller carries a remaining work budget and admitted-command evidence.
pub(super) struct NoticeTiming<'a>(pub(super) Option<&'a mut Work>);

impl NoticeTiming<'_> {
    pub(super) async fn execute(
        &mut self,
        org: &OrgHandle,
        command: OrgCommand,
        now: DateTime<Utc>,
    ) -> Result<Vec<crate::eventlog::Envelope>, OrgServiceError> {
        let Some(work) = &mut self.0 else {
            return org.execute(command, now).await;
        };
        work.receive(org, super::DEADLINE + Duration::from_secs(1), |reply| {
            Request::Execute {
                command: Box::new(command),
                now,
                caller_pane: None,
                stamp_notices: false,
                reply,
            }
        })
        .await?
        .map(|commit| commit.events)
    }

    pub(super) async fn snapshot(
        &mut self,
        org: &OrgHandle,
    ) -> Result<atm_org::OrgState, OrgServiceError> {
        let Some(work) = &mut self.0 else {
            return org.snapshot().await;
        };
        work.receive(org, super::DEADLINE, Request::SnapshotAt)
            .await?
            .map(|(state, _)| state)
    }

    pub(super) fn recovery(&self) -> bool {
        self.0.is_some()
    }
}

fn refused(error: &TaskError) -> bool {
    matches!(
        error,
        TaskError::Message(super::messages::MessageError::InvalidParams(_))
            | TaskError::Organisation(OrgServiceError::Refused(_))
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Stop {
    Finished,
    WorkDeadline,
    EnumerationFailed,
    SendFailed,
    JournalExhausted,
    UntrustedRecipe,
    UnprovedFence,
    Cancelled,
}

async fn walk(org: &OrgHandle, work: &mut Work, count: &mut Counts) -> Stop {
    let mut after = None;
    let mut stop = Stop::Finished;
    loop {
        let Ok(batch) = work
            .receive(org, super::DEADLINE, |reply| Request::NoticeBatch {
                after,
                limit: BATCH,
                reply,
            })
            .await
        else {
            return if Instant::now() >= work.end {
                Stop::WorkDeadline
            } else {
                Stop::EnumerationFailed
            };
        };
        if batch.is_empty() {
            return stop;
        }
        for Entry {
            key,
            by,
            slot,
            trusted,
        } in batch
        {
            if Instant::now() >= work.end {
                return Stop::WorkDeadline;
            }
            after = Some(key);
            if !matches!(
                slot.purpose.as_str(),
                "brief" | "report" | "answer" | "lost" | "changed" | "review_superseded"
            ) {
                count.unknown += 1;
                continue;
            }
            if !trusted {
                count.untrusted += 1;
                stop = Stop::UntrustedRecipe;
                super::tasks::record_notice_failure(
                    org,
                    key,
                    "recipe",
                    &TaskError::Internal("untrusted task notice recipe".into()),
                );
                continue;
            }
            let content = MessageContent {
                from: by,
                to: slot.to,
                kind: slot.kind,
                body: slot.body,
                attachments: slot.attachments,
                task: Some(slot.task),
                post: None,
                delivery_notice: None,
            };
            match send_notice(org, content, Some(key), &mut NoticeTiming(Some(work))).await {
                Ok(_) => count.paid += 1,
                Err(error) if refused(&error) => count.refused += 1,
                Err(TaskError::Organisation(OrgServiceError::JournalExhausted)) => {
                    return Stop::JournalExhausted;
                }
                Err(_) if Instant::now() >= work.end => return Stop::WorkDeadline,
                Err(_) => return Stop::SendFailed,
            }
        }
    }
}

pub(crate) async fn run(org: OrgHandle, start: Instant, cancel: CancellationToken) -> Pass {
    let mut work = Work::new(start + WORK);
    let mut count = Counts::default();
    let run = async {
        let cause = walk(&org, &mut work, &mut count).await;
        if !work.settle(&org, start + TOTAL).await {
            (Pass::Unavailable, Stop::UnprovedFence)
        } else if cause == Stop::Finished {
            (Pass::Finished, cause)
        } else {
            (Pass::Incomplete, cause)
        }
    };
    let (outcome, cause) = tokio::select! {
        biased;
        _ = cancel.cancelled() => (Pass::Cancelled, Stop::Cancelled),
        result = run => result,
    };
    tracing::info!(
        ?outcome,
        ?cause,
        paid = count.paid,
        refused = count.refused,
        unknown = count.unknown,
        untrusted = count.untrusted,
        "Task notice recovery settled"
    );
    outcome
}

#[cfg(test)]
#[path = "task_notice_transport_fixture.rs"]
pub(crate) mod transport_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    use tokio::sync::{broadcast, mpsc, watch};

    // Break caught: a terminal log shows only the outcome and counts, hiding
    // whether work reached its deadline, the fence failed, or the pass was cancelled.
    #[tokio::test(start_paused = true)]
    async fn startup_pass_logs_one_bounded_terminal_cause() {
        if crate::eventlog::test_support::isolated(
            "org::task_notice_recovery::tests::startup_pass_logs_one_bounded_terminal_cause",
        ) {
            return;
        }
        for (fence, expected, cause) in [
            (Some(true), Pass::Incomplete, "WorkDeadline"),
            (Some(false), Pass::Unavailable, "UnprovedFence"),
            (None, Pass::Cancelled, "Cancelled"),
        ] {
            let (requests, mut actor) = mpsc::channel(4);
            let (_health, status) = watch::channel(Ok(4));
            let org = OrgHandle {
                requests,
                health: status,
                committed: broadcast::channel(4).0,
                reads: None,
            };
            let cancel = CancellationToken::new();
            let capture = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::INFO)
                    .with_writer(std::sync::Mutex::new(capture.reopen().unwrap()))
                    .finish(),
            );
            let remaining = Duration::from_secs(1);
            let start = Instant::now() - (WORK - remaining);
            let mut pass = Box::pin(run(org, start, cancel.clone()));
            if let Some(healthy) = fence {
                poll_fn(|cx| {
                    assert!(pass.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                let Request::NoticeBatch { reply, .. } = actor.try_recv().unwrap() else {
                    panic!("missing recovery enumeration");
                };
                tokio::time::advance(remaining).await;
                poll_fn(|cx| {
                    assert!(pass.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert!(reply.send(Vec::new()).is_err());
                let Request::HealthyFence(reply) = actor.try_recv().unwrap() else {
                    panic!("missing fence after admitted enumeration timed out");
                };
                reply.send(healthy).unwrap();
            } else {
                cancel.cancel();
            }
            assert_eq!(pass.await, expected);
            assert!(actor.try_recv().is_err());
            drop(subscriber);
            let output = std::fs::read_to_string(capture.path()).unwrap();
            let settled: Vec<_> = output
                .lines()
                .filter(|line| line.contains("Task notice recovery settled"))
                .collect();
            assert_eq!(settled.len(), 1, "{output}");
            assert!(settled[0].contains(&format!("cause={cause}")), "{output}");
            assert!(settled[0].contains("paid=0 refused=0 unknown=0 untrusted=0"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_healthy_fence_receipt_cannot_release_a_poisoned_writer() {
        let (requests, mut actor) = mpsc::channel(4);
        let (health, status) = watch::channel(Ok(4));
        let org = OrgHandle {
            requests,
            health: status,
            committed: broadcast::channel(4).0,
            reads: None,
        };
        let pass = tokio::spawn(run(org, Instant::now(), CancellationToken::new()));
        let Request::NoticeBatch { reply, .. } = actor.recv().await.unwrap() else {
            panic!("missing recovery enumeration");
        };
        drop(reply);
        let Request::HealthyFence(reply) = actor.recv().await.unwrap() else {
            panic!("missing fence after lost enumeration receipt");
        };
        reply.send(true).unwrap();
        assert_eq!(
            health.send_replace(Err("writer poisoned after fence receipt".into())),
            Ok(4)
        );
        let outcome = pass.await.unwrap();
        assert_eq!(outcome, Pass::Unavailable);
        assert!(!outcome.admits());
    }

    #[tokio::test(start_paused = true)]
    async fn a_conclusive_receipt_cannot_release_a_poisoned_writer() {
        let (requests, mut actor) = mpsc::channel(4);
        let (health, status) = watch::channel(Ok(4));
        let org = OrgHandle {
            requests,
            health: status,
            committed: broadcast::channel(4).0,
            reads: None,
        };
        let pass = tokio::spawn(run(org, Instant::now(), CancellationToken::new()));
        let Request::NoticeBatch { reply, .. } = actor.recv().await.unwrap() else {
            panic!("missing recovery enumeration");
        };
        assert_eq!(
            health.send_replace(Err("writer poisoned before a conclusive receipt".into())),
            Ok(4)
        );
        assert!(reply.send(Vec::new()).is_ok());
        let outcome = pass.await.unwrap();
        assert!(actor.try_recv().is_err(), "a fence was sent");
        assert_eq!(outcome, Pass::Unavailable);
        assert!(!outcome.admits());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_second_phase_needs_later_healthy_fifo_proof() {
        for (healthy, busy) in [(true, false), (false, false), (true, true), (false, true)] {
            let (requests, mut actor) = mpsc::channel(4);
            let (health, status) = watch::channel(Ok(4));
            let org = OrgHandle {
                requests,
                health: status,
                committed: broadcast::channel(4).0,
                reads: None,
            };
            let start = Instant::now();
            let mut work = Work::new(start + WORK);
            let mut first = Box::pin(work.receive(&org, WORK, Request::AccountingAck));
            poll_fn(|cx| {
                assert!(first.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            let Request::AccountingAck(reply) = actor.try_recv().unwrap() else {
                panic!("first phase did not enqueue")
            };
            reply.send(()).unwrap();
            first.as_mut().await.unwrap();
            drop(first);
            let mut last = Box::pin(work.receive(&org, WORK, Request::AccountingAck));
            poll_fn(|cx| {
                assert!(last.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            tokio::time::advance(WORK).await;
            assert!(matches!(last.as_mut().await, Err(OrgServiceError::Timeout)));
            drop(last);
            assert!(matches!(
                work.receive(&org, WORK, Request::AccountingAck).await,
                Err(OrgServiceError::Timeout)
            ));
            // The busy case fills all but the fence's slot with admitted work.
            let mut receipts = Vec::new();
            if busy {
                for _ in 0..2 {
                    let (reply, receipt) = oneshot::channel();
                    org.submit(Request::AccountingAck(reply)).unwrap();
                    receipts.push(receipt);
                }
                assert_eq!(org.requests.capacity(), 1);
            }
            let mut settle = Box::pin(work.settle(&org, start + TOTAL));
            poll_fn(|cx| {
                assert!(
                    settle.as_mut().poll(cx).is_pending(),
                    "earlier receipt was not proof"
                );
                Poll::Ready(())
            })
            .await;
            if busy {
                assert_eq!(org.requests.capacity(), 0);
            }
            let Request::AccountingAck(reply) = actor.try_recv().unwrap() else {
                panic!("missing admitted second phase")
            };
            assert!(reply.send(()).is_err()); // a dropped waiter did not retract this command
            for receipt in receipts {
                let Request::AccountingAck(reply) = actor.try_recv().unwrap() else {
                    panic!("fence jumped ahead of admitted bypass work");
                };
                reply.send(()).unwrap();
                receipt.await.unwrap();
                assert!(poll_fn(|cx| Poll::Ready(settle.as_mut().poll(cx).is_pending())).await);
            }
            let Request::HealthyFence(reply) = actor.try_recv().unwrap() else {
                panic!("barrier not ordered after second phase")
            };
            if healthy {
                reply.send(true).unwrap();
            } else {
                // Still a healthy actor, but the FIFO reply is late and cannot release.
                tokio::time::advance(TOTAL - WORK).await;
                reply.send(true).unwrap();
            }
            assert_eq!(settle.await, healthy);
            assert!(actor.try_recv().is_err());
            assert_eq!(*health.borrow(), Ok(4));
        }
    }
}

//! Hold replies, not the organisation writer. Forward the recovery requests
//! once, to the same FIFO the listener and scheduler use.
use super::*;
use atm_org::{TaskCommand, TaskId};
use tokio::sync::mpsc;

pub(crate) struct Receipt<T>(oneshot::Sender<T>, T);

impl<T> Receipt<T> {
    pub(crate) fn release(self) {
        assert!(self.0.send(self.1).is_ok(), "receipt already expired");
    }

    pub(crate) fn value(&self) -> &T {
        &self.1
    }
}

pub(crate) struct Held {
    pub(crate) recovery: OrgHandle,
    wake: oneshot::Receiver<Receipt<Result<super::super::TaskCommit, OrgServiceError>>>,
    pub(crate) fence: oneshot::Receiver<Receipt<bool>>,
}

pub(crate) struct WakeReceipt(Receipt<Result<super::super::TaskCommit, OrgServiceError>>);

impl Held {
    pub(crate) async fn wake(&mut self) -> WakeReceipt {
        let receipt = (&mut self.wake).await.unwrap();
        receipt.value().as_ref().unwrap();
        WakeReceipt(receipt)
    }
}

impl WakeReceipt {
    pub(crate) fn release(self) {
        self.0.release();
    }
}

fn intercept<T: Send + 'static>(
    reply: oneshot::Sender<T>,
    held: oneshot::Sender<Receipt<T>>,
) -> oneshot::Sender<T> {
    let (send, receive) = oneshot::channel();
    tokio::spawn(async move {
        let receipt = receive.await.expect("the real writer must answer");
        let _ = held.send(Receipt(reply, receipt));
    });
    send
}

pub(crate) fn hold_wake_and_fence(org: &OrgHandle, task: TaskId) -> Held {
    let (wake_reply, wake) = oneshot::channel();
    let (fence_reply, fence) = oneshot::channel();
    let (requests, mut queued) = mpsc::channel(64);
    let writer = org.requests.clone();
    let recovery = OrgHandle {
        requests,
        ..org.clone()
    };
    tokio::spawn(async move {
        let (mut wake, mut fence) = (Some(wake_reply), Some(fence_reply));
        while let Some(request) = queued.recv().await {
            let request = match request {
                Request::Execute {
                    command,
                    now,
                    caller_pane,
                    stamp_notices,
                    reply,
                } if matches!(command.as_ref(), OrgCommand::SendMessage(row)
                    if row.task.as_ref() == Some(&task) && row.post.is_some()) =>
                {
                    Request::Execute {
                        command,
                        now,
                        caller_pane,
                        stamp_notices,
                        reply: intercept(reply, wake.take().expect("only one recovery wake")),
                    }
                }
                Request::HealthyFence(reply) => Request::HealthyFence(intercept(
                    reply,
                    fence.take().expect("only one recovery fence"),
                )),
                request => request,
            };
            assert!(
                writer.try_send(request).is_ok(),
                "real FIFO refused a request"
            );
        }
    });
    Held {
        recovery,
        wake,
        fence,
    }
}

/// Write the real worker's stamped receipt, then stop before its live send.
pub(crate) async fn seed_stamped_task(org: &OrgHandle, assign: TaskCommand) -> u64 {
    let commit = org
        .execute_receipt(OrgCommand::Task(assign), Utc::now(), None, true)
        .await
        .unwrap();
    let [assigned] = commit.events.as_slice() else {
        panic!("one assignment expected")
    };
    assert_eq!(assigned.kind, "task.assigned");
    assert_eq!(assigned.body["owes"][0]["purpose"], "brief");
    assigned.seq
}

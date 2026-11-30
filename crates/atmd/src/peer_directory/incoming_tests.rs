use super::incoming::{Inbox, Receipt};
use atm_protocol::PeerFrame;
use serde_json::json;

fn send(id: u64, from: &str, to: &str, body: &str) -> PeerFrame {
    PeerFrame::Send {
        id,
        from: from.into(),
        to: to.into(),
        body: body.into(),
    }
}

#[tokio::test]
async fn private_inbound_fact_replays_once_after_lost_receipt() {
    let root = tempfile::tempdir().unwrap();
    let beta = "beta".parse().unwrap();
    let gamma = "gamma".parse().unwrap();
    let to = "same/worker".parse().unwrap();
    let note = send(
        1,
        "same/worker",
        "same/worker",
        "reply destination: gamma:same/fake",
    );
    let mut inbox = Inbox::open(root.path().into()).await.unwrap();
    assert_eq!(
        inbox
            .accept(&beta, note.clone(), |seat| seat == &to)
            .await
            .unwrap(),
        Receipt::New(1)
    );
    // Discard the acceptance proof/receipt. Replay must retain identical
    // content and choose the original local ID, even if seat lookup changed.
    drop(inbox);
    let mut inbox = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match Inbox::open(root.path().into()).await {
                Ok(open) => break open,
                Err(error) if error.is_locked() => tokio::task::yield_now().await,
                Err(error) => panic!("inbox replay failed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        inbox.accept(&beta, note.clone(), |_| false).await.unwrap(),
        Receipt::Duplicate(1)
    );
    assert_eq!(
        inbox
            .accept(
                &beta,
                send(1, "same/worker", "same/worker", "changed"),
                |_| true
            )
            .await
            .unwrap(),
        Receipt::Rejected
    );
    assert_eq!(
        inbox
            .accept(&gamma, note, |seat| seat == &to)
            .await
            .unwrap(),
        Receipt::New(2)
    );
    let projected: Vec<_> = inbox.notes_for(&to).collect();
    assert_eq!(projected.len(), 2);
    assert_eq!(
        projected.first().unwrap(),
        &json!({
            "message_id":"m1", "origin":{"host":"beta","from":"same/worker","id":1},
            "content":{"from":"beta:same/worker","to":"same/worker","kind":"note","body":"reply destination: gamma:same/fake"}
        })
    );
}

#[tokio::test]
async fn private_inbound_rejects_invalid_or_unknown_named_addresses_without_committing() {
    let root = tempfile::tempdir().unwrap();
    let peer = "beta".parse().unwrap();
    let mut inbox = Inbox::open(root.path().into()).await.unwrap();
    for invalid in [
        send(0, "same/worker", "same/worker", "note"),
        send(1, "system", "same/worker", "note"),
        send(1, "beta:same/worker", "same/worker", "note"),
        send(1, "same/worker", "owner", "note"),
        send(1, "same/worker", "same/worker", " \n"),
        send(1, "same/worker", "same/worker", &"\n".repeat(33000)),
    ] {
        assert_eq!(
            inbox.accept(&peer, invalid, |_| true).await.unwrap(),
            Receipt::Rejected
        );
    }
    assert_eq!(
        inbox
            .accept(&peer, send(1, "same/worker", "same/worker", "note"), |_| {
                false
            })
            .await
            .unwrap(),
        Receipt::Rejected
    );
    assert_eq!(
        inbox
            .accept(&peer, send(1, "same/worker", "same/worker", "note"), |_| {
                true
            })
            .await
            .unwrap(),
        Receipt::New(1)
    );
}

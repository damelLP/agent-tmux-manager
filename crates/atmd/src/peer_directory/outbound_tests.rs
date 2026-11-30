use super::outbound::{Journal, Note};
use atm_protocol::PeerFrame;

fn note() -> Note {
    Note {
        local: "alpha".parse().unwrap(),
        host: "beta".parse().unwrap(),
        from: "same/worker".parse().unwrap(),
        to: "same/worker".parse().unwrap(),
        body: "just a note".into(),
    }
}

async fn reopen(path: std::path::PathBuf) -> Journal {
    // The previous writer releases the exclusive lock on its detached thread.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match Journal::open(path.clone()).await {
                Ok(journal) => return journal,
                Err(error) if error.is_locked() => tokio::task::yield_now().await,
                Err(error) => panic!("reopen failed: {error}"),
            }
        }
    })
    .await
    .expect("journal lock was not released")
}

#[tokio::test]
async fn peer_outbound_replays_exact_pending_note_and_retires_only_matched_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(dir.path().into()).await.unwrap();
    assert_eq!(journal.queue(note()).await.unwrap(), 1);
    assert_eq!(journal.queue(note()).await.unwrap(), 2);
    drop(journal);

    let mut journal = reopen(dir.path().into()).await;
    let beta = "beta".parse().unwrap();
    let alpha = "alpha".parse().unwrap();
    let gamma = "gamma".parse().unwrap();
    assert_eq!(
        journal.next(&alpha, &beta),
        Some(PeerFrame::Send {
            id: 1,
            from: "same/worker".into(),
            to: "same/worker".into(),
            body: "just a note".into(),
        })
    );
    assert!(journal.next(&gamma, &beta).is_none());
    assert!(journal.next(&alpha, &gamma).is_none());

    let receipt = |id, accepted| PeerFrame::Receipt { id, accepted };
    assert_eq!(
        journal
            .resolve(&alpha, &gamma, receipt(1, true))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        journal
            .resolve(&gamma, &beta, receipt(1, true))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        journal
            .resolve(&alpha, &beta, receipt(99, true))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        journal
            .resolve(&alpha, &beta, receipt(1, false))
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(
        journal
            .resolve(&alpha, &beta, receipt(1, true))
            .await
            .unwrap(),
        None
    );
    drop(journal);

    let mut journal = reopen(dir.path().into()).await;
    assert!(matches!(
        journal.next(&alpha, &beta),
        Some(PeerFrame::Send { id: 2, .. })
    ));
    assert_eq!(
        journal
            .resolve(&alpha, &beta, receipt(2, true))
            .await
            .unwrap(),
        Some(true)
    );
    drop(journal);
    assert!(reopen(dir.path().into())
        .await
        .next(&alpha, &beta)
        .is_none());
}

#[tokio::test]
async fn peer_outbound_queue_rejects_blank_oversized_or_full_before_append() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(dir.path().into()).await.unwrap();
    let mut blank = note();
    blank.body = " \n".into();
    assert!(journal.queue(blank).await.is_err());
    let mut long = note();
    long.body = "\n".repeat(33_000);
    assert!(
        journal.queue(long).await.is_err(),
        "escaped line exceeds the transport ceiling"
    );
    for id in 1..=128 {
        assert_eq!(journal.queue(note()).await.unwrap(), id);
    }
    assert!(journal.queue(note()).await.is_err());
    drop(journal);
    assert!(reopen(dir.path().into()).await.queue(note()).await.is_err());
}

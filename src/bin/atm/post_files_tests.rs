#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    future::{poll_fn, Future},
    task::Poll,
};
use tokio::sync::oneshot;

#[test]
fn unchanged_requires_matching_byte_count_size_and_ctime() {
    let before = (8, 20, 30);
    assert!(unchanged(before, before, 8));
    for (after, copied) in [
        (before, 7),
        (before, 9),
        ((9, 20, 30), 8),
        ((8, 21, 30), 8),
        ((8, 20, 31), 8),
    ] {
        assert!(
            !unchanged(before, after, copied),
            "{after:?}, copied {copied}"
        );
    }
}

#[test]
fn snapshot_leaf_is_nonempty_visible_and_safe() {
    use std::os::unix::ffi::OsStrExt;

    assert_eq!(leaf(Some(OsStr::new("..."))), "file");
    assert_eq!(leaf(Some(OsStr::from_bytes(b"note-\xff.md"))), "file");
    assert_eq!(leaf(Some(OsStr::new("..build notes.MD"))), "build_notes.MD");
    assert_eq!(leaf(None), "file");
}

// Break: waiting for a stalled worker on cancellation, or losing the original slot.
#[tokio::test]
async fn stalled_worker_cannot_hold_the_command_open() {
    let mut paths = ["original.md".to_owned()];
    let (started, entered) = oneshot::channel();
    let (finish, hold) = std::sync::mpsc::channel();
    let (closed, closed_rx) = oneshot::channel();
    let budget = Duration::from_secs(3600);
    let mut copy = Box::pin(rewrite_with(&mut paths, budget, move |_, tx| {
        started.send(()).unwrap();
        if hold.recv().is_ok() {
            let _ = closed.send(tx.is_closed());
        }
    }));
    poll_fn(|cx| {
        assert!(copy.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    entered.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(budget).await;
    // The worker is still blocked. The outer virtual timeout is only a hang guard.
    let result = timeout(Duration::from_secs(60), copy).await.unwrap();
    assert_eq!(result.unwrap_err().to_string(), "copy timed out");
    assert_eq!(paths, ["original.md"]);
    finish.send(()).unwrap();
    assert!(closed_rx.await.unwrap());
}

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use futures_util::poll;
use std::{
    future::ready,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

// Synthetic: private fixture links and pages; each injected fetch is local to the test.
const HOST: &str = "chat.fixture.invalid";
const URL: &str = "https://page.fixture.invalid/secret/path?private=opaque";
const GUARD: Duration = Duration::from_secs(30);

fn post(n: usize) -> PostId {
    PostId(format!("m{n}"))
}
fn deadline() -> Instant {
    Instant::now() + GUARD
}
fn found() -> Page {
    Page {
        title: "Fixture preview".into(),
        site: "Fixture".into(),
        description: None,
        image: Some("https://never-fetch.invalid/picture".into()),
    }
}

async fn fixture<F: Future<Output = Option<Page>> + Send + 'static>(
    get: impl Fn(String, CancellationToken, OwnedSemaphorePermit) -> F + Send + Sync + 'static,
    now: impl Fn() -> Instant + Send + Sync + 'static,
    log: impl Fn(&str) + Send + Sync + 'static,
) -> (tempfile::TempDir, Arc<Previews>) {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::prepare(
        tmp.path().join("store"),
        vec![],
        "fixture".into(),
        HOST.into(),
    )
    .await
    .unwrap();
    (
        tmp,
        Previews::new(store, HOST.into(), CancellationToken::new(), get, now, log),
    )
}

#[tokio::test]
async fn third_fetch_waits_for_a_slot_until_its_gate_is_released() {
    let (started, mut starts) = mpsc::unbounded_channel();
    let (_tmp, previews) = fixture(
        move |url, _, slot| {
            let (finish, gate) = oneshot::channel();
            started.send((url, finish)).unwrap();
            async move {
                gate.await.unwrap();
                drop(slot);
                Some(found())
            }
        },
        Instant::now,
        |_| {},
    )
    .await;
    let stop = CancellationToken::new();
    let mut a = Box::pin(previews.fetch_one("https://a.invalid/".into(), deadline(), stop.clone()));
    let mut b = Box::pin(previews.fetch_one("https://b.invalid/".into(), deadline(), stop.clone()));
    let mut c = Box::pin(previews.fetch_one("https://c.invalid/".into(), deadline(), stop));
    assert!(poll!(&mut a).is_pending());
    assert!(poll!(&mut b).is_pending());
    let (url, release_a) = starts.try_recv().unwrap();
    assert_eq!(url, "https://a.invalid/");
    let (_, release_b) = starts.try_recv().unwrap();
    assert!(poll!(&mut c).is_pending());
    assert!(matches!(
        starts.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    release_a.send(()).unwrap();
    assert!(a.await.is_some());
    assert!(poll!(&mut c).is_pending());
    let (url, release_c) = starts.try_recv().unwrap();
    assert_eq!(url, "https://c.invalid/");
    release_b.send(()).unwrap();
    release_c.send(()).unwrap();
    assert!(b.await.is_some());
    assert!(c.await.is_some());
}

#[tokio::test]
async fn dropped_post_keeps_fetch_slots_occupied_until_cancelled_jobs_finish() {
    timeout(GUARD, async {
        let (started, mut starts) = mpsc::unbounded_channel();
        let (cancelled, mut cancellations) = mpsc::unbounded_channel();
        let (logged, mut outcomes) = mpsc::unbounded_channel();
        let (_tmp, previews) = fixture(
            move |url, stop, slot| {
                let (finish, cleanup) = oneshot::channel();
                started.send((url.clone(), finish)).unwrap();
                let cancelled = cancelled.clone();
                async move {
                    stop.cancelled().await;
                    cancelled.send(url).unwrap();
                    cleanup.await.unwrap();
                    drop(slot);
                    None
                }
            },
            Instant::now,
            move |line| logged.send(line.to_owned()).unwrap(),
        )
        .await;
        let mut abandoned = tokio::spawn({
            let previews = previews.clone();
            async move {
                previews
                    .set(
                        post(1),
                        vec!["https://a.invalid/".into(), "https://b.invalid/".into()],
                        deadline(),
                    )
                    .await
            }
        });
        let (_, cleanup_a) = tokio::select! {
            first = starts.recv() => first.unwrap(),
            early = &mut abandoned => panic!("post returned before fetching: {early:?}"),
        };
        let (_, cleanup_b) = starts.recv().await.unwrap();
        abandoned.abort();
        assert!(abandoned.await.unwrap_err().is_cancelled());
        previews
            .remove(post(1), "https://a.invalid/".into(), deadline())
            .await
            .unwrap();
        assert!(!previews
            .store
            .snapshot()
            .contains(&post(1), "https://a.invalid/"));
        for _ in 0..2 {
            assert!(outcomes.recv().await.unwrap().ends_with(": cancelled"));
        }
        assert!(previews.slots.try_acquire().is_err());
        cancellations.recv().await.unwrap();
        cancellations.recv().await.unwrap();
        let stop = CancellationToken::new();
        let mut next =
            Box::pin(previews.fetch_one("https://c.invalid/".into(), deadline(), stop.clone()));
        assert!(poll!(&mut next).is_pending());
        assert!(matches!(
            starts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        cleanup_a.send(()).unwrap();
        cleanup_b.send(()).unwrap();
        let proof = async {
            let (url, cleanup_c) = starts.recv().await.unwrap();
            assert_eq!(url, "https://c.invalid/");
            stop.cancel();
            assert_eq!(cancellations.recv().await.unwrap(), "https://c.invalid/");
            cleanup_c.send(()).unwrap();
        };
        let (result, ()) = tokio::join!(next, proof);
        assert!(result.is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn delete_during_fetch_tombstones_only_the_listed_link() {
    timeout(GUARD, async {
        let (started, mut starts) = mpsc::unbounded_channel();
        let (_dir, previews) = fixture(
            move |_, _, slot| {
                let (finish, wait) = oneshot::channel();
                started.send(finish).unwrap();
                async move {
                    wait.await.unwrap();
                    drop(slot);
                    Some(found())
                }
            },
            Instant::now,
            |_| {},
        )
        .await;
        let set = tokio::spawn({
            let previews = previews.clone();
            async move { previews.set(post(1), vec![URL.into()], deadline()).await }
        });
        let finish = starts.recv().await.unwrap();
        previews
            .remove(post(1), "https://unlisted.invalid/".into(), deadline())
            .await
            .unwrap();
        assert!(!previews
            .store
            .snapshot()
            .contains(&post(1), "https://unlisted.invalid/"));
        previews
            .remove(post(1), URL.into(), deadline())
            .await
            .unwrap();
        finish.send(()).unwrap();
        assert!(set.await.unwrap().unwrap().is_empty());
        assert!(previews.store.snapshot().contains(&post(1), URL));
        assert!(previews
            .set(post(1), vec![URL.into()], deadline())
            .await
            .unwrap()
            .is_empty());
        assert!(starts.try_recv().is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn overlong_fetched_card_is_not_saved_and_store_still_opens() {
    let (dir, previews) = fixture(
        |url, _, _| {
            let mut page = found();
            if url == URL {
                page.title = "x".repeat(141);
            }
            ready(Some(page))
        },
        Instant::now,
        |_| {},
    )
    .await;
    let good = "https://good.invalid/";
    let cards = previews
        .set(post(1), vec![URL.into(), good.into()], deadline())
        .await
        .unwrap();
    assert_eq!(cards.iter().map(|c| &*c.url).collect::<Vec<_>>(), [good]);
    drop(previews);
    let reopened = Store::prepare(
        dir.path().join("store"),
        vec![],
        "fixture".into(),
        HOST.into(),
    )
    .await
    .unwrap();
    assert_eq!(reopened.snapshot().cards(&post(1)), cards);
}

#[tokio::test]
async fn eleventh_post_in_rolling_minute_is_refused_before_fetch() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let gets = Arc::new(AtomicUsize::new(0));
    let (_tmp, previews) = fixture(
        {
            let gets = gets.clone();
            move |_, _, _| {
                gets.fetch_add(1, Ordering::Relaxed);
                ready(Some(found()))
            }
        },
        {
            let now = now.clone();
            move || *now.lock().unwrap()
        },
        |_| {},
    )
    .await;
    for n in 1..=10 {
        assert!(previews
            .set(post(n), vec![URL.into()], deadline())
            .await
            .is_ok());
    }
    assert_eq!(gets.load(Ordering::Relaxed), 10);
    *now.lock().unwrap() += Duration::from_secs(59);
    assert_eq!(
        previews.set(post(11), vec![URL.into()], deadline()).await,
        Err(Failure::Rate)
    );
    assert_eq!(gets.load(Ordering::Relaxed), 10);
    *now.lock().unwrap() += Duration::from_secs(1);
    assert!(previews
        .set(post(11), vec![URL.into()], deadline())
        .await
        .is_ok());
    assert_eq!(gets.load(Ordering::Relaxed), 11);
}

#[tokio::test]
async fn request_deadline_backs_off_only_the_started_link() {
    timeout(GUARD * 4, async {
        let (started, mut starts) = mpsc::unbounded_channel();
        let (logged, mut outcomes) = mpsc::unbounded_channel();
        let (_tmp, previews) = fixture(
            move |url, stop, slot| {
                started.send((url, stop.clone())).unwrap();
                async move {
                    stop.cancelled().await;
                    drop(slot);
                    None
                }
            },
            Instant::now,
            move |line| logged.send(line.to_owned()).unwrap(),
        )
        .await;
        let _other_slot = previews.slots.acquire().await.unwrap();
        let other = "https://other.invalid/";
        let request = tokio::spawn({
            let previews = previews.clone();
            async move {
                previews
                    .set(post(1), vec![URL.into(), other.into()], deadline())
                    .await
            }
        });
        let (active, child) = starts.recv().await.unwrap();
        let queued = if active == URL { other } else { URL };
        tokio::time::pause(); // disk work is done: only the injected fetch and deadline remain
        tokio::time::advance(GUARD + Duration::from_secs(1)).await;
        assert!(request.await.unwrap().unwrap().is_empty());
        assert!(outcomes.recv().await.unwrap().ends_with(": failed"));
        assert!(
            child.is_cancelled(),
            "deadline must cancel the started getter"
        );
        let _released = previews.slots.acquire().await.unwrap();
        assert!(starts.try_recv().is_err());
        let mut limits = previews.limits.lock().await;
        assert!(limits.suppressed(&active, Instant::now()));
        assert!(!limits.suppressed(queued, Instant::now()));
        drop(limits);
        tokio::time::resume();
        previews
            .remove(post(1), queued.into(), deadline())
            .await
            .unwrap();
        assert!(!previews.store.snapshot().contains(&post(1), queued));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn slot_wait_expiry_does_not_call_the_getter_or_suppress_the_link() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (_tmp, previews) = fixture(
        {
            let calls = calls.clone();
            move |_, _, _| {
                calls.fetch_add(1, Ordering::Relaxed);
                ready(Some(found()))
            }
        },
        Instant::now,
        |_| {},
    )
    .await;
    tokio::time::pause();
    let held = previews.slots.acquire_many(2).await.unwrap();
    let mut queued = Box::pin(previews.fetch_one(URL.into(), deadline(), CancellationToken::new()));
    assert!(poll!(&mut queued).is_pending());
    tokio::time::advance(GUARD).await;
    assert!(queued.await.is_none());
    assert!(!previews.limits.lock().await.suppressed(URL, Instant::now()));
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    drop(held);
}

#[tokio::test]
async fn disconnected_fetch_is_not_a_failure_even_if_cleanup_crosses_deadline() {
    let (release, cleanup) = oneshot::channel();
    let cleanup = Mutex::new(Some(cleanup));
    let (_tmp, previews) = fixture(
        move |_, stop, slot| {
            let wait = cleanup.lock().unwrap().take().unwrap();
            async move {
                stop.cancelled().await;
                wait.await.unwrap();
                drop(slot);
                None
            }
        },
        Instant::now,
        |_| {},
    )
    .await;
    tokio::time::pause();
    let stop = CancellationToken::new();
    let mut fetch = Box::pin(previews.fetch_one(URL.into(), deadline(), stop.clone()));
    assert!(poll!(&mut fetch).is_pending());
    stop.cancel();
    assert!(poll!(&mut fetch).is_pending());
    tokio::time::advance(GUARD + Duration::from_secs(1)).await;
    release.send(()).unwrap();
    assert!(fetch.await.is_none());
    assert!(!previews.limits.lock().await.suppressed(URL, Instant::now()));
}

#[tokio::test]
async fn failure_is_suppressed_per_url_for_ten_minutes_only_and_logs_just_host() {
    let now = Arc::new(Mutex::new(Instant::now()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let logs = Arc::new(Mutex::new(Vec::new()));
    let (_tmp, previews) = fixture(
        {
            let calls = calls.clone();
            move |url, _, _| {
                calls.lock().unwrap().push(url);
                ready(None)
            }
        },
        {
            let now = now.clone();
            move || *now.lock().unwrap()
        },
        {
            let logs = logs.clone();
            move |line| logs.lock().unwrap().push(line.to_owned())
        },
    )
    .await;
    assert_eq!(
        previews
            .set(post(1), vec![URL.into()], deadline())
            .await
            .unwrap(),
        []
    );
    previews
        .remove(post(1), URL.into(), deadline())
        .await
        .unwrap();
    assert!(!previews.store.snapshot().contains(&post(1), URL));
    *now.lock().unwrap() += Duration::from_secs(599);
    assert_eq!(
        previews
            .set(post(2), vec![URL.into()], deadline())
            .await
            .unwrap(),
        []
    );
    assert_eq!(*calls.lock().unwrap(), [URL]);
    let other = "https://page.fixture.invalid/other?tag=private";
    previews
        .set(post(3), vec![other.into()], deadline())
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), [URL, other]);
    *now.lock().unwrap() += Duration::from_secs(1);
    previews
        .set(post(4), vec![URL.into()], deadline())
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), [URL, other, URL]);
    assert_eq!(
        *logs.lock().unwrap(),
        ["Chat preview page.fixture.invalid: failed"; 3]
    );
}

#[tokio::test]
async fn set_reorders_and_drops_links_without_refetching_retained_cards() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (_tmp, previews) = fixture(
        {
            let calls = calls.clone();
            move |url, _, _| {
                calls.lock().unwrap().push(url);
                ready(Some(found()))
            }
        },
        Instant::now,
        |_| {},
    )
    .await;
    let id = post(1);
    let next = "https://next.fixture.invalid/";
    let newer = "https://third.fixture.invalid/";
    let urls = |result: Vec<Card>| result.into_iter().map(|card| card.url).collect::<Vec<_>>();
    assert_eq!(
        urls(
            previews
                .set(id.clone(), vec![URL.into(), next.into()], deadline())
                .await
                .unwrap()
        ),
        [URL, next]
    );
    assert_eq!(
        urls(
            previews
                .set(
                    id.clone(),
                    vec![next.into(), newer.into(), next.into()],
                    deadline()
                )
                .await
                .unwrap()
        ),
        [next, newer]
    );
    assert_eq!(
        urls(
            previews
                .set(id.clone(), vec![newer.into(), next.into()], deadline())
                .await
                .unwrap()
        ),
        [newer, next]
    );
    assert!(previews
        .set(id.clone(), vec![], deadline())
        .await
        .unwrap()
        .is_empty());
    let mut seen = calls.lock().unwrap().clone();
    seen.sort_unstable();
    assert_eq!(seen, [next, URL, newer]);
    assert!(previews.store.snapshot().cards(&id).is_empty());
}

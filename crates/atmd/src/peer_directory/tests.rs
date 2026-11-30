use super::*;
use crate::org::agent_find_tests::{expect, Rig};

fn lookup_router(rig: &Rig) -> (watch::Sender<Option<Arc<Directory>>>, MethodRouter) {
    let (tx, rx) = watch::channel(None);
    let mut router = MethodRouter::default();
    agent_find::register(
        &mut router,
        rig.org.clone(),
        FindCoverage::PeerRequested(Some(find_lease(rx))),
    )
    .unwrap();
    (tx, router)
}

fn leased(incarnation: &str, version: u64) -> Directory {
    Directory {
        host: "alpha".parse().unwrap(),
        peer: "beta".parse().unwrap(),
        remote: Some(CachedSeats {
            expires: Some(Instant::now() + FRESH),
            head: (incarnation.parse().unwrap(), version),
            // The registration decision must use the durable entries, not these rows.
            names: vec![],
        }),
    }
}

#[tokio::test]
async fn find_uses_only_live_lease_for_the_actor_head() {
    const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let rig = Rig::new().await;
    rig.bind().await;
    let (tx, router) = lookup_router(&rig);
    expect(&router, "same/missing", "unavailable").await;
    rig.install(&[]).await;
    tx.send_replace(Some(Arc::new(leased(PEER, 0))));
    expect(&router, "same/missing", "not_found").await;
    rig.install(&[("same/remote", 7)]).await;
    tokio::time::pause();
    expect(&router, "same/remote", "unavailable").await;
    tx.send_replace(Some(Arc::new(leased(
        "cccccccccccccccccccccccccccccccc",
        7,
    ))));
    expect(&router, "same/remote", "unavailable").await;
    let mut current = leased(PEER, 7);
    tx.send_replace(Some(Arc::new(current.clone())));
    expect(&router, "same/remote", "found").await;
    expect(&router, "other/remote", "not_found").await;
    tokio::time::advance(FRESH).await;
    expect(&router, "same/remote", "unavailable").await;
    current = leased(PEER, 7);
    tx.send_replace(Some(Arc::new(current.clone())));
    current.offline(&tx);
    expect(&router, "same/remote", "unavailable").await;
    tx.send_replace(Some(Arc::new(leased(PEER, 7))));
    expect(&router, "same/remote", "found").await;
    drop(tx);
    expect(&router, "same/remote", "unavailable").await;
}

#[tokio::test]
async fn find_replay_does_not_restore_lease() {
    const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let mut rig = Rig::new().await;
    rig.seat("same/twice").await;
    rig.bind().await;
    rig.install(&[("same/twice", 6), ("same/remote", 7)]).await;
    let (tx, router) = lookup_router(&rig);
    tx.send_replace(Some(Arc::new(leased(PEER, 7))));
    expect(&router, "same/remote", "found").await;
    drop((tx, router));

    rig.reopen().await;
    let (_tx, router) = lookup_router(&rig);
    expect(&router, "same/remote", "unavailable").await;
    expect(&router, "same/twice", "ambiguous").await;
}

#[tokio::test]
async fn find_incomplete_local_advertisement() {
    let rig = Rig::new().await;
    rig.seat("same/worker").await;
    for index in 1..MAX_SEATS {
        rig.seat(&format!("same/seat-{index}")).await;
    }
    rig.bind().await;
    rig.install(&[("same/remote", 7)]).await;
    let (tx, router) = lookup_router(&rig);
    tx.send_replace(Some(Arc::new(leased(
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        7,
    ))));
    expect(&router, "same/worker", "found").await;
    rig.seat("same/overflow").await;
    // Same live lease; the committed 513th name invalidates coverage immediately.
    expect(&router, "same/worker", "unavailable").await;
    expect(&router, "same/missing", "unavailable").await;
}

#[tokio::test]
async fn find_config_request_is_not_single_host() {
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::new().await;
    rig.seat("same/worker").await;
    let plain = rig.router();
    expect(&plain, "same/worker", "found").await;
    let mut router = MethodRouter::default();
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    // A peer setting exists, but the worker can never read this missing file.
    register(
        &mut router,
        rig.org.clone(),
        dir.path().to_owned(),
        Some((dir.path().join("absent.toml"), cancel)),
    )
    .unwrap();
    expect(&router, "same/worker", "unavailable").await;
    expect(&router, "same/missing", "unavailable").await;
}

#[tokio::test(start_paused = true)]
async fn newer_durable_head_fences_the_old_lease_before_it_expires() {
    let old: InstalledPeerVersion = ("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".parse().unwrap(), 41);
    let newer = (old.0.clone(), 44);
    let known = Instant::now();
    let cache = CachedSeats {
        expires: Some(known + FRESH),
        head: old.clone(),
        names: vec!["p/old".parse().unwrap()],
    };
    assert!(cache.online(Some(&old), known));
    tokio::time::advance(FRESH / 2).await;
    assert!(
        cache.online(Some(&old), Instant::now()),
        "old timer is still live"
    );
    assert!(
        !cache.online(Some(&newer), Instant::now()),
        "a lost completion cannot hide the new install"
    );
    assert!(!cache.online(None, Instant::now()));
    assert_eq!(cache.names, ["p/old".parse().unwrap()]);
    tokio::time::advance(FRESH / 2).await;
    assert!(!cache.online(Some(&old), Instant::now()));
}

#[tokio::test]
async fn seat_frames_fit_the_real_transport_limit_and_hash_the_golden_bytes() {
    use atm_org::{Incarnation, PeerSeats, SeatEntry};
    let inc: Incarnation = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap();
    let max = crate::eventlog::OrgSequence::MAX;
    let big = PeerSeats {
        incarnation: inc.clone(),
        version: max,
        entries: (0..512)
            .map(|i| SeatEntry {
                name: format!("{}/{i:032}", "b".repeat(32)).parse().unwrap(),
                number: max - 511 + i,
            })
            .collect(),
    };
    let empty = PeerSeats {
        incarnation: inc.clone(),
        version: 0,
        entries: vec![],
    };
    let once = PeerSeats {
        incarnation: inc.clone(),
        version: 4127,
        entries: vec![SeatEntry {
            name: "same/worker".parse().unwrap(),
            number: 4127,
        }],
    };
    for (list, digest) in [
        (
            &empty,
            "2fcc7c54909394faecd642cf28dd6696da7fd6397d0123f6f4a1c4a2fdab035a",
        ),
        (
            &once,
            "25ced2b428772594dd7215f5b11aec539cfbcfe5343ab537e9cb4a7e94009ae0",
        ),
        (
            &big,
            "35bb32be90a7168f1c1e8e14abe91c05b830103429b6cef018ebe8e51172f146",
        ),
    ] {
        assert_eq!(seats::head(list).digest, digest);
        assert_eq!(&seats::parse(seats::frame(list), &inc).unwrap(), list);
    }
    let largest = serde_json::to_vec(&seats::frame(&big)).unwrap();
    assert_eq!(largest.len() + 1, 52_936);
    let cancel = CancellationToken::new();
    let b = Budget {
        until: Instant::now() + SETUP,
        cancel: &cancel,
    };
    let (mut a, mut b_stream) = crate::peer_transport::tests::mail_streams(b).await;
    let mut padded = largest;
    padded.resize(MAX_IO - 1, b' ');
    padded.push(b'\n');
    let (sent, received) = tokio::join!(a.write_all(&padded, b), read_frame(&mut b_stream, b));
    sent.unwrap();
    assert_eq!(seats::parse(received.unwrap(), &inc).unwrap(), big);
    padded.insert(padded.len() - 1, b' ');
    assert!(matches!(
        a.write_all(&padded, b).await,
        Err(TransportError::TooLarge)
    ));
    let (first, second) = padded.split_at(MAX_IO / 2);
    let (sent, received) = tokio::join!(
        async {
            a.write_all(first, b).await?;
            a.write_all(second, b).await
        },
        read_frame(&mut b_stream, b)
    );
    sent.unwrap();
    assert!(matches!(
        received,
        Err(Error::Transport(TransportError::TooLarge))
    ));
}
use std::{
    cell::Cell,
    future::{pending, ready},
};

#[test]
fn only_an_unchanged_valid_device_keeps_its_listener() {
    let original = Some(Device::fixture(2));
    let replacement = Some(Device::fixture(3));
    let mut active = Binding {
        device: None,
        listener: None,
    };
    assert!(active.update(original));
    active.listener = Some("original");
    assert!(!active.update(original));
    assert_eq!(active.listener, Some("original"));
    assert!(active.update(replacement));
    assert_eq!(active.listener, None);
    active.listener = Some("replacement");
    assert!(active.update(None));
    assert_eq!(active.listener, None);
    assert!(active.update(replacement));
    assert_eq!(active.listener, None);
}

#[tokio::test(start_paused = true)]
async fn a_pending_operation_is_dropped_on_observed_loss() {
    let cancel = CancellationToken::new();
    let original = Device::fixture(2);
    let mut observations = [Some(original), None].into_iter();
    let started = Instant::now();
    let result = while_current(
        || ready(observations.next().flatten()),
        original,
        &cancel,
        pending::<()>(),
    )
    .await;
    assert_eq!(result, None);
    assert_eq!(started.elapsed(), RECHECK * 2);
}

#[tokio::test(start_paused = true)]
async fn slow_valid_observations_do_not_starve_exchange_progress() {
    let cancel = CancellationToken::new();
    let device = Device::fixture(2);
    let result = tokio::time::timeout(
        Duration::from_millis(1600),
        while_current(
            || async {
                tokio::time::sleep(RECHECK * 3).await;
                Some(device)
            },
            device,
            &cancel,
            async {
                tokio::time::sleep(RECHECK * 2).await;
                "snapshot"
            },
        ),
    )
    .await;
    assert_eq!(result, Ok(Some("snapshot")));
}

#[tokio::test(start_paused = true)]
async fn exchange_deadline_drops_pending_work_during_a_slow_observation() {
    struct RecordDrop<'a>(&'a Cell<Option<Instant>>);
    impl Drop for RecordDrop<'_> {
        fn drop(&mut self) {
            self.0.set(Some(Instant::now()));
        }
    }

    let cancel = CancellationToken::new();
    let device = Device::fixture(2);
    let deadline = Instant::now() + RECHECK * 2;
    let dropped = Cell::new(None);
    let exchange = within(
        Budget {
            until: deadline,
            cancel: &cancel,
        },
        async {
            let _drop = RecordDrop(&dropped);
            pending::<()>().await;
        },
    );
    let result = tokio::time::timeout(
        Duration::from_millis(1600),
        while_current(
            || async {
                tokio::time::sleep(RECHECK * 3).await;
                Some(device)
            },
            device,
            &cancel,
            exchange,
        ),
    )
    .await;
    assert_eq!(
        dropped.get(),
        Some(deadline),
        "operation outlived its deadline"
    );
    assert!(matches!(result, Ok(Some(Err(TransportError::Deadline)))));
}

#[tokio::test(start_paused = true)]
async fn a_slow_in_flight_observation_cannot_replace_the_post_result_check() {
    let cancel = CancellationToken::new();
    let original = Device::fixture(2);
    let replacement = Device::fixture(3);
    let mut observations = [Some(original), Some(replacement)].into_iter();
    let completed = Cell::new(false);
    let result = while_current(
        || {
            let observed = observations.next().flatten();
            async move {
                tokio::time::sleep(RECHECK * 3).await;
                observed
            }
        },
        original,
        &cancel,
        async {
            tokio::time::sleep(RECHECK * 2).await;
            completed.set(true);
            "snapshot"
        },
    )
    .await;
    assert!(
        completed.get(),
        "the exchange did not complete during observation"
    );
    assert_eq!(
        result, None,
        "the old observation cannot authorize publication"
    );
}

#[tokio::test(start_paused = true)]
async fn a_finished_exchange_cannot_publish_after_a_device_replacement() {
    let cancel = CancellationToken::new();
    let original = Device::fixture(2);
    let replacement = Device::fixture(3);
    assert_eq!(
        while_current(
            || ready(Some(replacement)),
            original,
            &cancel,
            ready("snapshot")
        )
        .await,
        None
    );
    assert_eq!(
        while_current(
            || ready(Some(replacement)),
            replacement,
            &cancel,
            ready("snapshot")
        )
        .await,
        Some("snapshot")
    );
}

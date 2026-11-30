use super::{
    incoming::{Inbox, Receipt},
    mail::{round, MatchedReceipt},
    outbound::Journal,
    *,
};
use std::path::Path;

fn incarnation() -> Incarnation {
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".parse().unwrap()
}

fn seat_frame(name: Option<&AgentId>) -> PeerFrame {
    seats::frame(&PeerSeats {
        incarnation: incarnation(),
        version: u64::from(name.is_some()),
        entries: name
            .into_iter()
            .map(|name| atm_org::SeatEntry {
                name: name.clone(),
                number: 1,
            })
            .collect(),
    })
}

async fn seat_ids(frame: PeerFrame) -> Result<Vec<AgentId>, Error> {
    Ok(seats::parse(frame, &incarnation())?
        .entries
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

struct Side {
    host: HostId,
    peer: HostId,
    seat: AgentId,
    out: Journal,
    inbox: Inbox,
}

impl Side {
    async fn open(root: &Path, host: &str, peer: &str) -> Self {
        Self {
            host: host.parse().unwrap(),
            peer: peer.parse().unwrap(),
            seat: "same/worker".parse().unwrap(),
            out: Journal::open(root.join(format!("{host}-out")))
                .await
                .unwrap(),
            inbox: Inbox::open(root.join(format!("{host}-in"))).await.unwrap(),
        }
    }

    async fn queue(&mut self, host: HostId, to: AgentId, body: &str) -> u64 {
        self.out
            .queue(Note {
                local: self.host.clone(),
                host,
                from: self.seat.clone(),
                to,
                body: body.into(),
            })
            .await
            .unwrap()
    }

    fn next(&self) -> Option<PeerFrame> {
        self.out.next(&self.host, &self.peer)
    }

    fn seats(&self) -> PeerFrame {
        seat_frame(Some(&self.seat))
    }

    async fn exchange(
        &mut self,
        stream: &mut PeerStream<HostId>,
        initiator: bool,
        b: Budget<'_>,
    ) -> Result<Vec<AgentId>, Error> {
        let device = Device::fixture(2);
        let (seats, next) = (self.seats(), self.next());
        round(
            stream,
            seats,
            next,
            initiator,
            b,
            (
                async |peer, frame| {
                    Ok(self
                        .inbox
                        .accept(peer, frame, |id| id == &self.seat)
                        .await
                        .unwrap()
                        .accepted())
                },
                seat_ids,
            ),
            async |matched| persist(matched, &mut self.out, &self.host, b, Some(device)).await,
        )
        .await
    }
}

async fn persist(
    matched: MatchedReceipt,
    journal: &mut Journal,
    local: &HostId,
    b: Budget<'_>,
    observed: Option<Device>,
) -> Result<(), Error> {
    matched
        .commit(
            journal,
            local,
            b,
            Device::fixture(2),
            std::future::ready(observed),
        )
        .await
}

fn budget(cancel: &CancellationToken) -> Budget<'_> {
    Budget {
        until: Instant::now() + SETUP,
        cancel,
    }
}

async fn reopen_journal(root: PathBuf) -> Journal {
    tokio::time::timeout(SETUP, async {
        loop {
            match Journal::open(root.clone()).await {
                Ok(journal) => break journal,
                Err(error) if error.is_locked() => tokio::task::yield_now().await,
                Err(error) => panic!("outbox replay failed: {error}"),
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn peer_mail_sends_both_directions_after_pairing() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let root = tempfile::tempdir().unwrap();
    let mut alpha = Side::open(root.path(), "alpha", "beta").await;
    let mut beta = Side::open(root.path(), "beta", "alpha").await;
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    assert_eq!(
        alpha
            .queue(beta.host.clone(), beta.seat.clone(), "original")
            .await,
        1
    );
    let (a, z) = tokio::join!(
        alpha.exchange(&mut client, true, b),
        beta.exchange(&mut server, false, b)
    );
    assert_eq!(a.unwrap(), vec![beta.seat.clone()]);
    assert_eq!(z.unwrap(), vec![alpha.seat.clone()]);
    assert!(alpha.next().is_none());
    let origin = beta.inbox.notes_for(&beta.seat).next().unwrap();
    assert_eq!(origin["content"]["from"], "alpha:same/worker");
    let dest = serde_json::from_value(origin["origin"]["host"].clone()).unwrap();
    let recipient = serde_json::from_value(origin["origin"]["from"].clone()).unwrap();
    assert_eq!(beta.queue(dest, recipient, "answer").await, 1);

    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (a, z) = tokio::join!(
        alpha.exchange(&mut client, true, b),
        beta.exchange(&mut server, false, b)
    );
    assert_eq!(a.unwrap(), vec![beta.seat.clone()]);
    assert_eq!(z.unwrap(), vec![alpha.seat.clone()]);
    assert!(beta.next().is_none());
    let answer = alpha.inbox.notes_for(&alpha.seat).next().unwrap();
    assert_eq!(answer["content"]["body"], "answer");
    assert_eq!(answer["content"]["from"], "beta:same/worker");
    assert_eq!(answer["origin"]["id"], 1);
}

#[tokio::test]
async fn peer_mail_retries_the_same_durable_note_after_lost_receipt_and_replay() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let root = tempfile::tempdir().unwrap();
    let mut alpha = Side::open(root.path(), "alpha", "beta").await;
    let mut beta = Side::open(root.path(), "beta", "alpha").await;
    assert_eq!(
        alpha
            .queue(beta.host.clone(), beta.seat.clone(), "offline")
            .await,
        1
    );
    let queued = alpha.next().unwrap();
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (interrupted, ()) = tokio::join!(alpha.exchange(&mut client, true, b), async {
        let frame = read_frame(&mut server, b).await.unwrap();
        assert_eq!(
            beta.inbox
                .accept(server.expected_peer(), frame, |id| id == &beta.seat)
                .await
                .unwrap(),
            Receipt::New(1)
        );
        drop(server); // Lose the receipt after the durable fact, before sending anything.
    });
    assert!(interrupted.is_err());
    assert_eq!(alpha.next(), Some(queued.clone()));
    drop(beta.inbox);
    let receive_root = root.path().join("beta-in");
    beta.inbox = tokio::time::timeout(SETUP, async {
        loop {
            match Inbox::open(receive_root.clone()).await {
                Ok(inbox) => break inbox,
                Err(error) if error.is_locked() => tokio::task::yield_now().await,
                Err(error) => panic!("inbox replay failed: {error}"),
            }
        }
    })
    .await
    .unwrap();
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (a, z) = tokio::join!(
        alpha.exchange(&mut client, true, b),
        round(
            &mut server,
            beta.seats(),
            None,
            false,
            b,
            (
                async |peer, frame| {
                    let replay = beta
                        .inbox
                        .accept(peer, frame, |id| id == &beta.seat)
                        .await
                        .unwrap();
                    assert_eq!(replay, Receipt::Duplicate(1));
                    Ok(replay.accepted())
                },
                seat_ids
            ),
            async |_| panic!("no outbound attempt"),
        )
    );
    assert!(a.is_ok() && z.is_ok());
    assert!(alpha.next().is_none());
    assert_eq!(beta.inbox.notes_for(&beta.seat).count(), 1);
}

#[tokio::test]
async fn peer_mail_persists_matched_receipt_before_failed_directory_and_reopens_next_head() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let root = tempfile::tempdir().unwrap();
    let mut alpha = Side::open(root.path(), "alpha", "beta").await;
    let mut beta = Side::open(root.path(), "beta", "alpha").await;
    for (expected, body) in [(1, "accepted"), (2, "following")] {
        assert_eq!(
            alpha
                .queue(beta.host.clone(), beta.seat.clone(), body)
                .await,
            expected
        );
    }
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (failed, ()) = tokio::join!(alpha.exchange(&mut client, true, b), async {
        let note = read_frame(&mut server, b).await.unwrap();
        assert_eq!(
            beta.inbox
                .accept(server.expected_peer(), note, |id| id == &beta.seat)
                .await
                .unwrap(),
            Receipt::New(1)
        );
        write_frame(
            &mut server,
            PeerFrame::Receipt {
                id: 1,
                accepted: true,
            },
            b,
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame(&mut server, b).await.unwrap(),
            PeerFrame::Seats { .. }
        ));
        // The later directory step fails independently of the valid receipt.
        let mut broken = beta.seats();
        if let PeerFrame::Seats { entries, .. } = &mut broken {
            entries.first_mut().unwrap().name = "owner".into();
        }
        write_frame(&mut server, broken, b).await.unwrap();
    });
    assert!(matches!(failed, Err(Error::BadFrame)));
    drop(alpha.out);
    alpha.out = reopen_journal(root.path().join("alpha-out")).await;
    assert!(matches!(alpha.next(), Some(PeerFrame::Send { id: 2, .. })));
    assert_eq!(beta.inbox.notes_for(&beta.seat).count(), 1);

    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (a, z) = tokio::join!(
        alpha.exchange(&mut client, true, b),
        beta.exchange(&mut server, false, b)
    );
    assert!(a.is_ok() && z.is_ok());
    assert!(alpha.next().is_none());
    let ids: Vec<_> = beta
        .inbox
        .notes_for(&beta.seat)
        .map(|row| row["origin"]["id"].clone())
        .collect();
    assert_eq!(ids, vec![serde_json::json!(1), serde_json::json!(2)]);
}

#[tokio::test]
async fn peer_mail_rejects_a_receipt_that_is_not_for_the_attempt() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let seats = seat_frame(None);
    let note = PeerFrame::Send {
        id: 5,
        from: "same/a".into(),
        to: "same/b".into(),
        body: "note".into(),
    };
    let (rejected, ()) = tokio::join!(
        round(
            &mut client,
            seats,
            Some(note.clone()),
            true,
            b,
            (async |_, _| Ok(false), seat_ids),
            async |_| panic!("unmatched receipt was admitted")
        ),
        async {
            assert_eq!(read_frame(&mut server, b).await.unwrap(), note);
            write_frame(
                &mut server,
                PeerFrame::Receipt {
                    id: 6,
                    accepted: true,
                },
                b,
            )
            .await
            .unwrap();
        },
    );
    assert!(matches!(rejected, Err(Error::BadFrame)));
}

#[tokio::test]
async fn peer_mail_uncertain_receive_does_not_emit_positive_or_terminal_negative() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let root = tempfile::tempdir().unwrap();
    let mut alpha = Side::open(root.path(), "alpha", "beta").await;
    let mut beta = Side::open(root.path(), "beta", "alpha").await;
    assert_eq!(
        alpha
            .queue(beta.host.clone(), beta.seat.clone(), "retry me")
            .await,
        1
    );
    let pending = alpha.next();
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (sent, received) = tokio::join!(alpha.exchange(&mut client, true, b), async {
        let result = round(
            &mut server,
            beta.seats(),
            None,
            false,
            b,
            (
                async |peer, frame| {
                    assert_eq!(
                        beta.inbox
                            .accept(peer, frame, |id| id == &beta.seat)
                            .await
                            .unwrap(),
                        Receipt::New(1)
                    );
                    // An append may be durable even when the caller lacks confirmation.
                    Err(Error::Org(OrgServiceError::Timeout))
                },
                seat_ids,
            ),
            async |_| panic!("no outbound attempt"),
        )
        .await;
        drop(server);
        result
    });
    assert!(matches!(
        received,
        Err(Error::Org(OrgServiceError::Timeout))
    ));
    assert!(sent.is_err());
    assert_eq!(
        alpha.next(),
        pending,
        "neither receipt value should retire the note"
    );
}

#[tokio::test]
async fn peer_mail_receipt_from_a_replaced_device_does_not_retire_the_note() {
    let cancel = CancellationToken::new();
    let b = budget(&cancel);
    let root = tempfile::tempdir().unwrap();
    let mut alpha = Side::open(root.path(), "alpha", "beta").await;
    let mut beta = Side::open(root.path(), "beta", "alpha").await;
    let id = alpha
        .queue(beta.host.clone(), beta.seat.clone(), "keep pending")
        .await;
    let (mut client, mut server) = crate::peer_transport::tests::mail_streams(b).await;
    let (refused, ()) = tokio::join!(
        round(
            &mut client,
            alpha.seats(),
            alpha.next(),
            true,
            b,
            (async |_, _| Ok(false), seat_ids),
            async |matched| persist(
                matched,
                &mut alpha.out,
                &alpha.host,
                b,
                Some(Device::fixture(3))
            )
            .await
        ),
        async {
            let frame = read_frame(&mut server, b).await.unwrap();
            assert!(beta
                .inbox
                .accept(server.expected_peer(), frame, |_| true)
                .await
                .unwrap()
                .accepted());
            write_frame(&mut server, PeerFrame::Receipt { id, accepted: true }, b)
                .await
                .unwrap();
        }
    );
    assert!(matches!(refused, Err(Error::Config(_))));
    drop(alpha.out);
    alpha.out = reopen_journal(root.path().join("alpha-out")).await;
    assert!(matches!(alpha.next(), Some(PeerFrame::Send { id: 1, .. })));
}

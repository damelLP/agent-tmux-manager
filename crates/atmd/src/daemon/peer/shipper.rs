//! One ordered sender per enabled peer. Only the message log is a queue; a cursor is a restart hint.

use super::config::Peer;
use super::dial::{self, Why};
use super::door::{Answer, Deliver, Delivered, Reference};
use super::{note, now_ms, Daemon, Live};
use crate::daemon::route;
use crate::pulse::Pulse;
use crate::store::Store;
use atm_core::address::{Address, AddressKind};
use atm_core::id::{StoreId, ValidId};
use atm_core::message::Message;
use atm_core::render;
use atm_protocol::{code, PeerHold, PeerQueue};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::num::NonZeroU64;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::thread;

#[derive(Serialize, Deserialize)]
struct Cursor {
    store: StoreId,
    number: NonZeroU64,
}

#[derive(Default)]
struct Progress {
    number: u64,
    held: Option<PeerHold>,
}

pub(super) struct Shipper {
    path: PathBuf,
    boot_last: u64,
    progress: Mutex<Progress>,
    advanced: Condvar,
    retry: Pulse,
    pub(super) outbound: RwLock<()>,
    pub(super) inbound: RwLock<()>,
    pub(super) switch: Mutex<()>,
}

impl Shipper {
    pub(super) fn open(
        path: PathBuf,
        peer: &ValidId,
        store_id: Option<&StoreId>,
        last: u64,
    ) -> Self {
        let number = store_id.map_or(0, |id| match read_cursor(&path, id) {
            Ok(number) if number > last => {
                eprintln!("atmd: this store has gone back behind the cursor for '{peer}'; peers may refuse its messages for a while");
                last
            }
            Ok(number) => number,
            Err(error) => {
                eprintln!("atmd: could not read the cursor for '{peer}': {error}");
                0
            }
        });
        Self {
            path,
            boot_last: last,
            progress: Mutex::new(Progress { number, held: None }),
            advanced: Condvar::new(),
            retry: Pulse::default(),
            outbound: RwLock::new(()),
            inbound: RwLock::new(()),
            switch: Mutex::new(()),
        }
    }

    pub(super) fn peer_is_here(&self) {
        self.retry.bump();
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Once the off bit is set, no new exchange can get a permit for payloads. Do not hold the routing gate,
    /// or one direction's lock while waiting for the other: the peer may be calling us back.
    pub(super) fn finish_exchanges(&self) {
        drop(
            self.outbound
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
        drop(self.inbound.write().unwrap_or_else(PoisonError::into_inner));
    }

    /// The frozen off cut is settled, including all typed notices, before new sends can be admitted.
    pub(super) fn wait_through(&self, cut: u64) -> bool {
        let progress = self
            .advanced
            .wait_while(self.progress(), |p| {
                p.number < cut && p.held != Some(PeerHold::LocalFailure)
            })
            .unwrap_or_else(PoisonError::into_inner);
        progress.number >= cut
    }

    pub(super) fn held(&self) -> Option<PeerHold> {
        self.progress().held.clone()
    }

    pub(super) fn queue(
        &self,
        store: &Store,
        keep: &dyn Fn(&Message) -> bool,
    ) -> Option<PeerQueue> {
        let (number, held) = {
            let progress = self.progress();
            (progress.number, progress.held.clone())
        };
        let waiting = store.count_after(number, keep);
        (waiting != 0 || held.is_some()).then_some(PeerQueue { waiting, held })
    }

    /// Publish the state before logging a transition, and never log each retry of the same hold.
    fn hold(&self, why: Hold, message: &Message) -> bool {
        let mut progress = self.progress();
        let held = match why {
            Hold::NoAnswer => match progress.held.as_ref() {
                Some(PeerHold::Unreachable { since }) => PeerHold::Unreachable { since: *since },
                _ => PeerHold::Unreachable { since: now_ms() },
            },
            Hold::Starting => PeerHold::Starting {
                recipient: message.to.to_string(),
            },
            Hold::AtPeer => PeerHold::AtPeer,
            Hold::Unsupported => PeerHold::Unsupported,
            Hold::LocalFailure => PeerHold::LocalFailure,
        };
        let changed = progress.held.as_ref() != Some(&held);
        progress.held = Some(held);
        if changed {
            self.advanced.notify_all();
        }
        changed
    }

    fn settle(&self, d: &Daemon, live: &Live, peer: &Peer, store: StoreId, number: NonZeroU64) {
        let cursor = Cursor { store, number };
        let result = serde_json::to_vec(&cursor)
            .map_err(io::Error::other)
            .and_then(|bytes| crate::fs_atomic::write_private(&self.path, &bytes));
        if let Err(error) = result {
            note(&live.shipping_notes, || {
                format!("could not save the cursor for '{}': {error}", peer.name)
            });
        }
        // Typed notices are in the log, but a discarded final is only settled in the cursor. If that cursor
        // is lost and the link is on at the next startup, the final may be sent then, just like a refused final.
        let was_held = {
            let mut progress = self.progress();
            progress.number = number.get();
            self.advanced.notify_all();
            progress.held.take().is_some()
        };
        if was_held {
            d.changed().bump();
        }
    }

    fn run(&self, d: &Daemon, live: &Live, peer: &Peer) {
        let changed = d.store().changed();
        loop {
            let seen = changed.count();
            if let Some(message) = self.next(d.store(), &|m| for_peer(m, peer)) {
                // The same head stays here until it has a receipt, an answer, or a terminal refusal.
                self.ship(d, live, peer, &message);
            } else {
                changed.wait(seen, live.limits.ship_again);
            }
        }
    }

    fn next(&self, store: &Store, keep: &dyn Fn(&Message) -> bool) -> Option<Message> {
        let mut number = self.progress().number;
        loop {
            let (messages, next) = store.read_after(number, keep, 1);
            if next == number {
                return None;
            }
            let head = messages.into_iter().next();
            // Skip unrelated messages for both the next scan and the queue count. Include an unsettled head.
            self.progress().number = head.as_ref().map_or(next, |m| m.number().saturating_sub(1));
            self.advanced.notify_all();
            if head.is_some() {
                return head;
            }
            number = next;
        }
    }

    fn ship(&self, d: &Daemon, live: &Live, peer: &Peer, message: &Message) {
        let seen = self.retry.count();
        let (Some(number), Some(store_id)) =
            (NonZeroU64::new(message.number()), d.store().identity())
        else {
            // The scan still points at this head. Do not spin if its required store metadata is missing.
            self.hold(Hold::LocalFailure, message);
            self.retry.wait(seen, live.limits.ship_again);
            return;
        };
        // Recovered entries may already have been sent by the last daemon; the cursor only records
        // settled work. Remember any possible delivery for this head until it is settled.
        let mut possibly_delivered = number.get() <= self.boot_last;
        loop {
            // A list that opens during the exchange also ends this attempt's pause.
            let seen = self.retry.count();
            let attempt = if d.store().answered_by(&message.id, &message.to) {
                Attempt::Settled
            } else {
                attempt(
                    d,
                    live,
                    peer,
                    message,
                    &store_id,
                    number,
                    &mut possibly_delivered,
                )
            };
            let post = |notice: io::Result<bool>| {
                notice.map_err(|error| {
                    note(&live.shipping_notes, || {
                        format!("could not store a notice for {}: {error}", message.id)
                    });
                    Hold::LocalFailure
                })
            };
            let outcome = match attempt {
                Attempt::Settled => break,
                Attempt::Retry(why) => Err(why),
                Attempt::Notice(body) => post(route::peer_notice(d, message, body).map(|()| true)),
                Attempt::SwitchedOff => post(d.router().synchronized(|| {
                    if !live.is_off(&peer.name) {
                        return Ok(false);
                    }
                    route::peer_notice_under_gate(
                        d,
                        message,
                        format!("{} is switched off", peer.name),
                    )
                    .map(|()| true)
                })),
            };
            let hold = match outcome {
                Ok(true) => break,
                Ok(false) => continue,
                Err(why) => why,
            };
            if self.hold(hold, message) {
                d.changed().bump();
                note(&live.hold_notes, || {
                    format!(
                        "peer '{}' delivery held: {} ({})",
                        peer.name,
                        hold.label(),
                        message.to
                    )
                });
            }
            self.retry.wait(seen, live.limits.ship_again);
        }
        self.settle(d, live, peer, store_id, number);
    }
}

pub(super) fn start(d: &Arc<Daemon>, live: &Arc<Live>) {
    for peer in &live.federation.peers {
        let name = peer.name.clone();
        let (daemon, state) = (Arc::clone(d), Arc::clone(live));
        let spawned = thread::Builder::new()
            .name(format!("peer-ship-{name}"))
            .spawn(move || {
                if let (Some(worker), Some(peer)) = (
                    state.shippers.get(&name),
                    state.federation.peers.iter().find(|peer| peer.name == name),
                ) {
                    worker.run(&daemon, &state, peer);
                }
            });
        if let Err(error) = spawned {
            if let Some(worker) = live.shippers.get(&peer.name) {
                worker.progress().held = Some(PeerHold::LocalFailure);
                worker.advanced.notify_all();
                d.changed().bump();
            }
            note(&live.shipping_notes, || {
                format!("could not start shipping to '{}': {error}", peer.name)
            });
        }
    }
}

fn read_cursor(path: &Path, store_id: &StoreId) -> io::Result<u64> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    // Tiny even at the maximum number. A damaged path or file cannot block startup or exhaust memory.
    const MAX_CURSOR: usize = 256;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("cursor is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CURSOR as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CURSOR {
        return Err(io::Error::other("cursor is too long"));
    }
    let cursor: Cursor = serde_json::from_slice(&bytes)?;
    if &cursor.store != store_id {
        return Ok(0);
    }
    Ok(cursor.number.get())
}

pub(super) fn for_peer(message: &Message, peer: &Peer) -> bool {
    matches!(&message.to, Address::Remote(remote) if remote.peer() == peer.name.as_str())
}

#[derive(Clone, Copy)]
enum Hold {
    NoAnswer,
    Starting,
    AtPeer,
    Unsupported,
    LocalFailure,
}

impl Hold {
    fn label(self) -> &'static str {
        match self {
            Self::NoAnswer => "unreachable",
            Self::Starting => "starting",
            Self::AtPeer => "at_peer",
            Self::Unsupported => "unsupported",
            Self::LocalFailure => "local failure",
        }
    }
}

enum Attempt {
    Settled,
    SwitchedOff,
    Notice(String),
    Retry(Hold),
}

fn attempt(
    d: &Daemon,
    live: &Live,
    peer: &Peer,
    message: &Message,
    store_id: &StoreId,
    number: NonZeroU64,
    possibly_delivered: &mut bool,
) -> Attempt {
    if live.is_off(&peer.name) {
        return Attempt::SwitchedOff;
    }
    let Address::Remote(remote) = &message.to else {
        return Attempt::Settled;
    };
    if !matches!(message.from, Address::Agent(_) | Address::Person(_)) {
        return Attempt::Settled;
    }
    let to = if message.to.kind() == AddressKind::Person {
        format!("@{}", remote.name_there())
    } else {
        remote.name_there().to_owned()
    };
    let refused = |why: &str| Attempt::Notice(render::undeliverable(&message.to.to_string(), why));
    if (message.wants_answer() || message.fyi)
        && route::authorize_pair(d, &message.from, &message.to).is_err()
    {
        return if live.is_off(&peer.name) {
            Attempt::SwitchedOff
        } else {
            refused("the sender is no longer allowed to reach this peer")
        };
    }
    let reference =
        message
            .reply_to
            .and_then(|id| d.store().get(&id))
            .and_then(|about| match &about.origin {
                Some(origin) if origin.peer() == &peer.name => Some(Reference {
                    install: origin.peer().clone(),
                    store: origin.store().clone(),
                    number: origin.number(),
                }),
                Some(_) => None,
                None => Some(Reference {
                    install: live.federation.name.clone(),
                    store: store_id.clone(),
                    number: NonZeroU64::new(about.number())?,
                }),
            });
    let request = Deliver {
        store: store_id.clone(),
        number,
        from: message.from.to_string(),
        to,
        body: message.body.clone(),
        blocker: message.blocker,
        fyi: message.fyi,
        notice: message.notice,
        final_text: message.final_text,
        sent_at: message.sent_at.unwrap_or(message.at),
        reply_to: reference,
    };
    let Some(_permit) = live.permit(&peer.name, |shipper| &shipper.outbound) else {
        return Attempt::SwitchedOff;
    };
    let through = d.store().last_number();
    match dial::exchange(
        live.federation.name.as_str(),
        peer,
        live.limits.exchange,
        "deliver",
        request,
    ) {
        Ok(Answer::Result(result)) => {
            if result.is_object() && serde_json::from_value::<Delivered>(result).is_ok() {
                Attempt::Settled
            } else {
                *possibly_delivered = true;
                Attempt::Retry(Hold::AtPeer)
            }
        }
        Ok(Answer::Error(error)) => {
            note(&live.peer_errors, || {
                let preview: String = error.message.chars().take(200).collect();
                format!(
                    "peer '{}' gave a delivery error: {}",
                    peer.name,
                    render::one_line(&preview)
                )
            });
            match error.code.as_str() {
                code::NOT_FOUND => Attempt::Notice(if message.to.kind() == AddressKind::Person {
                    format!("{} cannot be reached", message.to)
                } else {
                    format!("no agent '{}' is running", message.to)
                }),
                code::REFUSED => refused("the other install refused the message"),
                code::PEER_OFF => {
                    live.peer_switched_off(d, &peer.name, through, Some(message.id));
                    let delivery = if *possibly_delivered {
                        "delivery is uncertain"
                    } else {
                        "not delivered"
                    };
                    Attempt::Notice(format!(
                        "{} has switched this link off; {delivery}",
                        peer.name
                    ))
                }
                code::INVALID_PARAMS => {
                    refused("the other install did not accept the message format")
                }
                code::CONFLICT => Attempt::Retry(Hold::Starting),
                code::UNKNOWN_METHOD => Attempt::Retry(Hold::Unsupported),
                // This attempt stored nothing; a previous attempt may still have delivered.
                code::CALLER_CHECK_FAILED => Attempt::Retry(Hold::AtPeer),
                // An unexpected authenticated error can follow commit (for example a failed hand-on).
                _ => {
                    *possibly_delivered = true;
                    Attempt::Retry(Hold::AtPeer)
                }
            }
        }
        Err(Why::RequestTooLong) => refused("it is too long to cross to another install"),
        Err(Why::MalformedReply) => {
            *possibly_delivered = true;
            Attempt::Retry(Hold::AtPeer)
        }
        Err(Why::NoReceipt(_)) => {
            *possibly_delivered = true;
            Attempt::Retry(Hold::NoAnswer)
        }
        Err(_) => Attempt::Retry(Hold::NoAnswer),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::message::Draft;
    use std::cell::Cell;

    #[test]
    fn a_queue_count_starts_at_the_unsettled_head() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let peer = Peer {
            name: "south".parse().unwrap(),
            address: "127.0.0.1:7412".parse().unwrap(),
            reach: super::super::config::Reach::All,
            key: super::super::handshake::PairKey::new([1; 32]),
            login: None,
        };
        let path = dir.path().join("south.cursor");
        let shipper = Shipper::open(path.clone(), &peer.name, None, 0);
        let append = |to| {
            store
                .append(Draft {
                    from: Address::Person("ada".into()),
                    to,
                    body: "hello".into(),
                    reply_to: None,
                    blocker: false,
                    fyi: false,
                    notice: false,
                    final_text: false,
                    firing: None,
                    sent_at: None,
                })
                .unwrap()
        };
        let checked = Cell::new(0);
        let keep = |m: &Message| {
            checked.set(checked.get() + 1);
            for_peer(m, &peer)
        };
        for _ in 0..2048 {
            append(Address::Agent("reviewer".into()));
        }
        assert!(shipper.next(&store, &keep).is_none());
        assert_eq!(checked.replace(0), 2048);
        assert!(shipper.queue(&store, &keep).is_none());
        assert_eq!(checked.get(), 0);

        append(Address::Agent("reviewer".into()));
        let to = Address::parse_wire("reviewer@south").unwrap();
        let first = append(to.clone());
        append(to.clone());
        append(to);
        let head = shipper.next(&store, &keep).unwrap();
        assert_eq!(head.id, first.id);
        shipper.hold(Hold::AtPeer, &head);
        checked.set(0);
        let queue = shipper.queue(&store, &keep).unwrap();
        assert_eq!(queue.waiting, 3);
        assert_eq!(queue.held, Some(PeerHold::AtPeer));
        assert_eq!(checked.get(), 3);
        assert!(!path.exists(), "a scan is not a settlement");
    }
}

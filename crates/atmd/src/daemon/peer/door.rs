//! The peer door: the TCP listener a paired daemon calls, one request per connection.
//!
//! A peer is a caller of its own kind. It is never a `Caller` and never reaches the owner's and the agents'
//! table in `daemon/mod.rs` or a channel's in `daemon/channel.rs`: its requests are the ones in [`table`],
//! and a request added elsewhere stays closed here until it is added here on purpose.
//!
//! What a reader should be able to check from this file:
//!
//! - [`admit`] is everything that happens before a request has opened under the pair's key. It writes one
//!   thing, the listener's nonce, and only once the first line named this install and a peer of its config
//!   calling from that peer's address. Every failure in it returns, and the connection closes with nothing
//!   more written.
//! - The source address is checked in [`accept`], on the door's own thread: before a byte is read, and
//!   before the call has a thread. A call from an address that is no peer's is closed there.
//! - A call from a peer's address gets a thread of its own for at most the exchange's limit, and nothing
//!   caps how many there are. So a peer whose address is 127.0.0.1 lets every process on this machine open
//!   threads here; a peer on another machine lets that machine.
//! - Once a request has opened there is one path to a reply: [`serve`] builds the answer, which cannot fail
//!   (an error is an answer), seals it with the [`ReplySealer`] that opening gave, and writes it. The sealer
//!   is consumed; a failed write ends the exchange.

use super::config::{Federation, Peer};
use super::handshake::{strict, Failed, Hello, ReplySealer, FIRST_LINE, LINE};
use super::whois;
use super::wire::{Stop, Wire};
use super::Live;
use crate::daemon::{read, route, watch::Recovery, Daemon};
use crate::store::{OriginStatus, PeerAppend};
use atm_core::address::Address;
use atm_core::id::{MessageId, StoreId, ValidId};
use atm_core::message::{Draft, Origin};
use atm_protocol::{code, WireError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long the door waits after an accept that failed for a reason of this machine (no descriptors left).
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// Say why the door is still closed if boot recovery takes this long. It does not time out recovery.
const RECOVERY_WARNING: Duration = Duration::from_secs(60);

/// How many lines of one kind are logged in one minute. The rest are counted.
const LOGGED_A_MINUTE: u32 = 5;

/// Whether the door listens, for `peer.list` and the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Door {
    /// Listening at its actual bound address (resolved when `listen` asks for port 0).
    Listening(SocketAddr),
    /// Not listening, and why.
    Closed(String),
}

/// A request as a peer sends it, inside the request box.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Asked<P = Value> {
    pub method: String,
    pub params: P,
}

/// What a peer gets back, inside the reply box.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Answer {
    Result(Value),
    Error(WireError),
}

/// The result of `list`. Receivers ignore fields added by later doors.
#[derive(Serialize, Deserialize)]
pub(super) struct Listed {
    pub agents: Vec<Row>,
}

/// One running agent a peer may reach: its name and its summary, and nothing else. This is the door's own
/// type, never a local one: what crosses to another install is closed by default, like the table, and a
/// field added to the local list stays here until it is added here on purpose.
#[derive(Serialize, Deserialize)]
pub(super) struct Row {
    pub name: String,
    pub summary: String,
}

/// `deliver` on the wire. The sender and recipient are written in their own install's local form.
#[derive(Serialize, Deserialize)]
pub(super) struct Deliver {
    pub store: StoreId,
    pub number: NonZeroU64,
    pub from: String,
    pub to: String,
    pub body: String,
    #[serde(default)]
    pub blocker: bool,
    #[serde(default)]
    pub fyi: bool,
    #[serde(default)]
    pub notice: bool,
    #[serde(default)]
    pub final_text: bool,
    pub sent_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Reference>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Reference {
    pub install: ValidId,
    pub store: StoreId,
    pub number: NonZeroU64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Delivered {
    pub taken: Taken,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Taken {
    Stored,
    Had,
}

/// A permanent refusal has no log line. Each peer's last refusal covers its store only. A new
/// store's refusal replaces that entry; the store separately remembers accepted origins and marks.
pub(super) struct Refusals {
    marks: Mutex<HashMap<ValidId, Rejected>>,
    rewinds: Mutex<Quiet>,
}

impl Default for Refusals {
    fn default() -> Self {
        Self {
            marks: Mutex::default(),
            rewinds: Mutex::new(Quiet::new(|n| {
                format!("{n} more peer store rewind warnings omitted")
            })),
        }
    }
}

struct Rejected {
    store: StoreId,
    number: NonZeroU64,
    error: WireError,
}

impl Refusals {
    fn previous(&self, origin: &Origin) -> Option<WireError> {
        let marks = self.marks.lock().unwrap_or_else(PoisonError::into_inner);
        let refused = marks
            .get(origin.peer())
            .filter(|r| &r.store == origin.store())?;
        match origin.number().cmp(&refused.number) {
            std::cmp::Ordering::Less => Some(below_mark()),
            std::cmp::Ordering::Equal => Some(refused.error.clone()),
            std::cmp::Ordering::Greater => None,
        }
    }

    /// Only a number above both marks reaches this point, under the routing gate.
    fn remember(&self, origin: &Origin, error: WireError) {
        self.marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                origin.peer().clone(),
                Rejected {
                    store: origin.store().clone(),
                    number: origin.number(),
                    error,
                },
            );
    }

    fn other_content(&self, origin: &Origin) -> WireError {
        let lines = self
            .rewinds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lines(Instant::now(), || {
                format!(
                    "peer '{}' store has gone back: number {} has other content",
                    origin.peer(),
                    origin.number()
                )
            });
        for line in lines {
            eprintln!("atmd: {line}");
        }
        WireError::new(
            code::REFUSED,
            "the message number already has different content",
        )
    }
}

/// What is sent if an answer cannot be written as JSON, so that the one path to a reply never fails.
const NO_ANSWER: &[u8] =
    br#"{"error":{"code":"internal","message":"the answer could not be written"}}"#;

/// Why a connection was closed.
#[derive(Debug, thiserror::Error)]
enum Shut {
    #[error("its address is not a peer's")]
    Source,
    #[error("it asked for '{0}', which is not this install's name")]
    NotThisInstall(String),
    #[error("it named itself '{0}', which is no peer here")]
    UnknownPeer(String),
    #[error("it named itself '{0}', which does not call from that address")]
    PeerAddress(String),
    #[error("{0}")]
    Handshake(#[from] Failed),
    #[error("{0}")]
    Wire(#[from] Stop),
}

/// Starts the door's thread. The door keeps trying to bind its address for as long as the daemon runs.
pub(super) fn start(d: Arc<Daemon>, live: Arc<Live>, recovery: Option<Recovery>) -> io::Result<()> {
    thread::Builder::new()
        .name("peer-door".into())
        .spawn(move || {
            if recovery.is_some() {
                live.set_door(Door::Closed("waiting for boot recovery".to_owned()));
            }
            after_boot(
                recovery,
                RECOVERY_WARNING,
                || eprintln!("atmd: the peer door is still waiting for boot recovery"),
                || listen(&d, &live),
            );
        })
        .map(|_| ())
}

fn after_boot(
    recovery: Option<Recovery>,
    warn_after: Duration,
    warn: impl FnOnce(),
    open: impl FnOnce(),
) {
    if let Some(recovery) = recovery {
        if recovery.join(warn_after, warn).is_err() {
            eprintln!("atmd: boot recovery ended unexpectedly");
        }
    }
    open();
}

fn listen(d: &Arc<Daemon>, live: &Arc<Live>) {
    let address = live.federation.listen;
    loop {
        // The standard library never sets SO_REUSEPORT: an address another process listens on is refused.
        match TcpListener::bind(address) {
            Ok(listener) => {
                let bound = listener.local_addr().unwrap_or(address);
                live.set_door(Door::Listening(bound));
                let why = accept(d, live, &listener);
                live.set_door(Door::Closed(why));
            }
            Err(error) => live.set_door(Door::Closed(error.to_string())),
        }
        thread::sleep(live.limits.bind_again);
    }
}

/// Takes calls until the listener itself fails, and says why it did.
fn accept(d: &Arc<Daemon>, live: &Arc<Live>, listener: &TcpListener) -> String {
    loop {
        let (stream, source) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(error) => match failure(&error) {
                Failure::ThatCall => continue,
                Failure::NoRoom => {
                    live.note_refused(|| format!("the peer door could not take a call: {error}"));
                    thread::sleep(ACCEPT_PAUSE);
                    continue;
                }
                Failure::Listener => return error.to_string(),
            },
        };
        // Before a byte is read, and before the call costs a thread: only a peer's address may speak at
        // all. Any other call is closed here, by dropping it.
        if !a_peers_address(&live.federation, source.ip()) {
            let shut = Shut::Source;
            live.note_refused(|| {
                format!("the peer door closed a call from {}: {shut}", source.ip())
            });
            continue;
        }
        let (daemon, federation) = (Arc::clone(d), Arc::clone(live));
        let spawned = thread::Builder::new()
            .name("peer-call".into())
            .spawn(move || call(&daemon, &federation, stream, source));
        if let Err(error) = spawned {
            live.note_refused(|| format!("the peer door could not take a call: {error}"));
        }
    }
}

/// What an accept that failed says about the door.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Something about the one call that was next. The listener is as it was: take the next call.
    ThatCall,
    /// This machine has no descriptor or no memory for a call right now. Wait a little, then go on.
    NoRoom,
    /// The listener itself. It is dropped, and its address bound again.
    Listener,
}

/// Only what is really the listener's ends it: until its address is bound again, another process of this
/// machine could take the port.
fn failure(error: &io::Error) -> Failure {
    match error.raw_os_error() {
        // The caller gave up before it was accepted, or a signal came.
        Some(libc::ECONNABORTED | libc::EINTR | libc::EAGAIN) => Failure::ThatCall,
        // Linux hands `accept` the network error that was pending on the new connection, as its own error
        // (accept(2)): these are about that connection, and are to be retried like EAGAIN. EPERM is a
        // firewall rule that forbids the one connection.
        Some(
            libc::ENETDOWN
            | libc::EPROTO
            | libc::ENOPROTOOPT
            | libc::EHOSTDOWN
            | libc::ENONET
            | libc::EHOSTUNREACH
            | libc::EOPNOTSUPP
            | libc::ENETUNREACH
            | libc::EPERM,
        ) => Failure::ThatCall,
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM) => Failure::NoRoom,
        _ => Failure::Listener,
    }
}

/// Whether `source` is the address of a peer of the settings. A peer that is off is not among them.
fn a_peers_address(federation: &Federation, source: IpAddr) -> bool {
    (federation.peers.iter()).any(|peer| calls_from(peer, source))
}

/// Whether `peer` calls from `source`: the address its settings give, by its IP alone, since a call's port
/// is whatever the caller's machine picked.
fn calls_from(peer: &Peer, source: IpAddr) -> bool {
    peer.address.ip().to_canonical() == source.to_canonical()
}

/// One connection, from accept to close.
fn call(d: &Daemon, live: &Live, stream: TcpStream, source: SocketAddr) {
    if let Err(shut) = serve(d, live, stream, source, live.limits.exchange) {
        // The names in `shut` passed the name check when the first line was read: at most 64 characters of
        // letters, digits, '.', '_' and '-'. Nothing else of what the caller sent is said.
        live.note_refused(|| format!("the peer door closed a call from {}: {shut}", source.ip()));
    }
}

fn serve(
    d: &Daemon,
    live: &Live,
    stream: TcpStream,
    source: SocketAddr,
    limit: Duration,
) -> Result<(), Shut> {
    let (mut wire, peer, request, sealer) = admit(&live.federation, stream, source.ip(), limit)?;
    // The request opened under this peer's key. From here on: one answer, one seal, one write.
    // Once admitted for payload, keep the permit until the write finishes. A switch to off sets the
    // bit before waiting for any such answers: they can finish, but none can cross after off returns.
    let permit = live.permit(&peer.name, |shipper| &shipper.inbound);
    let reply = if permit.is_none() {
        encode(&off_answer())
    } else if let Some(error) = peer
        .login
        .as_deref()
        .and_then(|login| whois::check(source.ip(), login, wire.deadline()).err())
    {
        let definite = error.definite();
        live.note_login_check(|| {
            let action = if definite {
                "refused"
            } else {
                "could not check"
            };
            format!(
                "the peer door {action} tailnet login for '{}': {error}",
                peer.name
            )
        });
        let error = if definite {
            WireError::new(
                code::REFUSED,
                "the calling device is not owned by the tailnet login this install expects",
            )
        } else {
            WireError::new(
                code::CALLER_CHECK_FAILED,
                "could not check the calling device's tailnet login",
            )
        };
        encode(&Answer::Error(error))
    } else {
        answer(
            d,
            &live.federation.name,
            peer,
            &live.refusals,
            &request,
            || live.is_off(&peer.name),
            || {
                if let Some(shipper) = live.shippers.get(&peer.name) {
                    shipper.peer_is_here();
                }
            },
        )
    };
    let fourth = sealer.seal(&reply)?;
    wire.write_line(&fourth)?;
    Ok(())
}

/// The exchange up to the opened request: who is calling, by the key that opened it. On any failure nothing
/// more is written, and the caller closes the connection by dropping it. `source` is a peer's address:
/// [`accept`] closed every other call before this.
fn admit(
    federation: &Federation,
    stream: TcpStream,
    source: IpAddr,
    limit: Duration,
) -> Result<(Wire, &Peer, Vec<u8>, ReplySealer), Shut> {
    let mut wire = Wire::new(stream, limit);
    let hello = Hello::read(&wire.read_line(FIRST_LINE)?)?;
    if hello.to() != federation.name.as_str() {
        return Err(Shut::NotThisInstall(hello.to().to_owned()));
    }
    // `Hello::read` refused a caller that names itself as it names us, and the config has no such peer.
    let peer = (federation.peers.iter())
        .find(|peer| peer.name.as_str() == hello.from())
        .ok_or_else(|| Shut::UnknownPeer(hello.from().to_owned()))?;
    // The address is some peer's. It must be the one of the peer the caller says it is.
    if !calls_from(peer, source) {
        return Err(Shut::PeerAddress(hello.from().to_owned()));
    }
    // The keys are bound to the names of this install's settings, which the first line only chose.
    let (second, keys) = hello.answer(&peer.key, peer.name.as_str(), federation.name.as_str())?;
    // The one thing written before a request opens: a nonce, which proves nothing and tells nothing.
    wire.write_line(&second)?;
    let (request, sealer) = keys.open(&wire.read_line(LINE)?)?;
    Ok((wire, peer, request, sealer))
}

/// The reply to an opened request, as the bytes to seal. It never fails: what cannot be done is an error
/// inside the reply.
fn answer(
    d: &Daemon,
    own: &ValidId,
    peer: &Peer,
    refusals: &Refusals,
    request: &[u8],
    is_off: impl FnOnce() -> bool,
    on_list: impl FnOnce(),
) -> Vec<u8> {
    let answer = match strict::<Asked>(request) {
        Ok(asked) => {
            let delivers = asked.method == "deliver";
            let dispatch =
                || match table(d, own, peer, refusals, &asked.method, asked.params, on_list) {
                    Ok(result) => Answer::Result(result),
                    Err(error) => Answer::Error(error),
                };
            if delivers {
                d.router()
                    .synchronized(|| if is_off() { off_answer() } else { dispatch() })
            } else {
                dispatch()
            }
        }
        Err(_) => Answer::Error(WireError::new(code::INVALID_PARAMS, "not a request")),
    };
    encode(&answer)
}

fn off_answer() -> Answer {
    Answer::Error(WireError::new(code::PEER_OFF, "this link is switched off"))
}

fn encode(answer: &Answer) -> Vec<u8> {
    serde_json::to_vec(answer).unwrap_or_else(|_| NO_ANSWER.to_vec())
}

/// The requests of a peer: a table of its own. A method that is not named here is unknown and does nothing,
/// whatever the local table knows by that name.
fn table(
    d: &Daemon,
    own: &ValidId,
    peer: &Peer,
    refusals: &Refusals,
    method: &str,
    params: Value,
    on_list: impl FnOnce(),
) -> Result<Value, WireError> {
    match method {
        "list" => {
            if !params.is_object() {
                return Err(WireError::new(
                    code::INVALID_PARAMS,
                    "list parameters must be an object",
                ));
            }
            // A list alone ends the retry pause. A retryable `deliver` cannot provoke one back.
            on_list();
            serde_json::to_value(list(d, peer)).map_err(|_| internal())
        }
        "deliver" => {
            let taken = deliver(d, own, peer, refusals, params)?;
            serde_json::to_value(Delivered { taken }).map_err(|_| internal())
        }
        _ => Err(WireError::new(code::UNKNOWN_METHOD, "unknown method")),
    }
}

fn no_recipient() -> WireError {
    WireError::new(code::NOT_FOUND, "no such recipient")
}

fn below_mark() -> WireError {
    WireError::new(
        code::REFUSED,
        "the message number is below the store's mark",
    )
}

fn internal() -> WireError {
    WireError::new(code::INTERNAL, "the request could not be completed")
}

/// Read, authorize, append, and offer under one routing cut. No network I/O here.
fn deliver(
    d: &Daemon,
    own: &ValidId,
    peer: &Peer,
    refusals: &Refusals,
    params: Value,
) -> Result<Taken, WireError> {
    let invalid = |why| WireError::new(code::INVALID_PARAMS, why);
    let local = |text: &str| match text.parse().ok() {
        Some(address @ (Address::Agent(_) | Address::Person(_))) => Ok(address),
        Some(Address::Remote(_) | Address::Group(_)) | None => {
            Err(invalid("from and to must be local agent or person names"))
        }
    };
    if !params.is_object()
        || params
            .get("reply_to")
            .is_some_and(|r| !r.is_null() && !r.is_object())
    {
        return Err(invalid("invalid deliver parameters"));
    }
    let p: Deliver =
        serde_json::from_value(params).map_err(|_| invalid("invalid deliver parameters"))?;
    let from = local(&p.from)?;
    let to = local(&p.to)?;
    if (p.fyi && (p.blocker || p.notice || p.final_text))
        || (p.notice && p.final_text)
        || (p.blocker && (p.notice || p.final_text))
    {
        return Err(invalid("incompatible message flags"));
    }
    route::sendable(&p.body).map_err(|_| invalid("the message body is empty or too long"))?;
    let name: ValidId = p
        .from
        .strip_prefix('@')
        .unwrap_or(&p.from)
        .parse()
        .map_err(|_| invalid("from must be a local agent or person name"))?;
    let from = Address::remote(&name, &peer.name, from.kind())
        .ok_or_else(|| invalid("from must be a local agent or person name"))?;
    let origin = Origin::new(peer.name.clone(), p.store, p.number);
    let draft = Draft {
        from,
        to,
        body: p.body,
        reply_to: None,
        blocker: p.blocker,
        fyi: p.fyi,
        notice: p.notice,
        final_text: p.final_text,
        firing: None,
        sent_at: Some(p.sent_at),
    };
    let below_stored = match d.store().origin_status(&origin, &draft) {
        OriginStatus::Had => return Ok(Taken::Had),
        OriginStatus::OtherContent => return Err(refusals.other_content(&origin)),
        OriginStatus::BelowMark => true,
        OriginStatus::New => false,
    };
    if let Some(previous) = refusals.previous(&origin) {
        return Err(previous);
    }
    if below_stored {
        return Err(below_mark());
    }
    let result = receive(d, own, refusals, p.reply_to.as_ref(), draft, &origin);
    if let Err(error) = &result {
        if matches!(error.code.as_str(), code::NOT_FOUND | code::REFUSED) {
            refusals.remember(&origin, error.clone());
        }
    }
    result
}

fn starting() -> WireError {
    WireError::new(code::CONFLICT, "the recipient is being started or stopped")
}

fn agent_target(d: &Daemon, name: &str) -> Result<(), WireError> {
    // A claim would itself keep a local start or stop from going ahead. Only observe its state.
    if d.is_busy(name) {
        return Err(starting());
    }
    let id = name
        .parse()
        .map_err(|_| WireError::new(code::INVALID_PARAMS, "invalid recipient"))?;
    route::agent_recipient(d, &id)
        .map(|_| ())
        .map_err(|error| match error {
            route::AgentRecipient::Missing => no_recipient(),
            route::AgentRecipient::Starting => starting(),
            route::AgentRecipient::Unmessageable(_) => {
                WireError::new(code::REFUSED, "the recipient's harness cannot be messaged")
            }
            route::AgentRecipient::Unavailable(reason) => WireError::new(code::REFUSED, reason),
            route::AgentRecipient::Internal(_) => internal(),
        })
}

fn receive(
    d: &Daemon,
    own: &ValidId,
    refusals: &Refusals,
    reference: Option<&Reference>,
    mut draft: Draft,
    origin: &Origin,
) -> Result<Taken, WireError> {
    route::authorize_pair(d, &draft.from, &draft.to).map_err(|_| no_recipient())?;
    if let Address::Agent(name) = &draft.to {
        agent_target(d, name)?;
    }
    draft.reply_to = reference.and_then(|r| {
        let message = if &r.install == own && d.store().identity().as_ref() == Some(&r.store) {
            d.store().get(&MessageId::new(r.number.get())?)
        } else if &r.install == origin.peer() {
            d.store().by_origin(&Origin::new(
                origin.peer().clone(),
                r.store.clone(),
                r.number,
            ))
        } else {
            None
        }?;
        message
            .between(&draft.from, &draft.to)
            .then_some(message.id)
    });
    match d
        .store()
        .append_peer(draft, origin.clone())
        .map_err(|_| internal())?
    {
        PeerAppend::Stored(message) => {
            // A failed stop-notice append is not retried on `had`: replaying hand-on could
            // turn an old, successfully delivered FYI into a false stop notice.
            route::hand_on(d, &message).map_err(|_| internal())?;
            Ok(Taken::Stored)
        }
        PeerAppend::Had => Ok(Taken::Had),
        PeerAppend::OtherContent => Err(refusals.other_content(origin)),
        PeerAppend::BelowMark => Err(below_mark()),
    }
}

/// The running agents this peer's `reach` names: what a local caller's `list` gives of them.
fn list(d: &Daemon, peer: &Peer) -> Listed {
    let agents = read::entries(d, false)
        .into_iter()
        .filter(|entry| entry.running && peer.reach.names(&entry.id))
        .map(|entry| Row {
            name: entry.id,
            summary: entry.summary,
        })
        .collect();
    Listed { agents }
}

/// Keeps one kind of line in the log to a few a minute, whatever causes them: a refused call costs its
/// caller nothing. The door's calls and the asking of peers each have their own, so that neither's lines
/// can use up the other's.
pub(super) struct Quiet {
    /// The line that counts what a minute left out.
    left_out: fn(u64) -> String,
    since: Instant,
    logged: u32,
    dropped: u64,
}

impl Quiet {
    /// For the calls the door closed.
    pub(super) fn calls() -> Self {
        Self::new(|calls| format!("the peer door closed {calls} more calls that are not logged"))
    }

    pub(super) fn login_checks() -> Self {
        Self::new(|count| {
            format!("the peer door did not log {count} more tailnet login check failures")
        })
    }

    /// For the peers that were reached and gave no list.
    pub(super) fn asks() -> Self {
        Self::new(|asks| format!("peers gave no list {asks} more times that are not logged"))
    }

    pub(super) fn shipping() -> Self {
        Self::new(|count| {
            format!("the peer shippers had {count} more local errors that are not logged")
        })
    }

    pub(super) fn shipping_holds() -> Self {
        Self::new(|count| format!("{count} more peer delivery hold changes are not logged"))
    }

    pub(super) fn peer_errors() -> Self {
        Self::new(|count| format!("{count} more peer delivery replies with errors are not logged"))
    }

    fn new(left_out: fn(u64) -> String) -> Self {
        Self {
            left_out,
            since: Instant::now(),
            logged: 0,
            dropped: 0,
        }
    }

    /// The lines to log now for one more of its kind: none once this minute's are used up, and first the
    /// count of what the last minute left out.
    pub(super) fn lines(&mut self, now: Instant, line: impl FnOnce() -> String) -> Vec<String> {
        let mut lines = Vec::new();
        if now.saturating_duration_since(self.since) >= Duration::from_secs(60) {
            if self.dropped > 0 {
                lines.push((self.left_out)(self.dropped));
            }
            *self = Self {
                left_out: self.left_out,
                since: now,
                logged: 0,
                dropped: 0,
            };
        }
        if self.logged < LOGGED_A_MINUTE {
            self.logged += 1;
            lines.push(line());
        } else {
            self.dropped += 1;
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::Reach;
    use super::super::handshake::PairKey;
    use super::*;
    use crate::daemon::schedule::Scheduler;
    use serde_json::json;

    fn daemon(home: &std::path::Path) -> Daemon {
        let schedules = Scheduler::open(
            home.join("schedules.json"),
            atm_core::limits::REPEAT_FLOOR,
            atm_core::limits::RETRY_GAP,
            atm_core::limits::BLOCKER_TIMEOUT,
        )
        .unwrap();
        Daemon::for_test(home, schedules)
    }

    fn south() -> Peer {
        Peer {
            name: "south".parse().unwrap(),
            address: "127.0.0.1:7412".parse().unwrap(),
            reach: Reach::All,
            key: PairKey::new([1; 32]),
            login: None,
        }
    }

    fn answered(d: &Daemon, request: &str) -> Value {
        let own = "north".parse().unwrap();
        serde_json::from_slice(&answer(
            d,
            &own,
            &south(),
            &Refusals::default(),
            request.as_bytes(),
            || false,
            || {},
        ))
        .unwrap()
    }

    #[test]
    fn a_busy_name_is_a_conflict_without_taking_its_claim() {
        let home = tempfile::tempdir().unwrap();
        let d = daemon(home.path());
        let hold = d.claim("builder").unwrap();
        assert_eq!(
            agent_target(&d, "builder").unwrap_err().code,
            code::CONFLICT
        );
        assert!(d.claim("builder").is_none());
        drop(hold);
        assert_eq!(
            agent_target(&d, "builder").unwrap_err().code,
            code::NOT_FOUND
        );
        assert!(d.claim("builder").is_some());
    }

    #[test]
    fn volatile_refusals_keep_only_one_store_per_peer() {
        let origin = |peer: &str, store: &str, number| {
            Origin::new(
                peer.parse().unwrap(),
                StoreId::try_from(store.to_owned()).unwrap(),
                NonZeroU64::new(number).unwrap(),
            )
        };
        let first = "0123456789abcdef0123456789abcdef";
        let next = "fedcba9876543210fedcba9876543210";
        let old = origin("south", first, 9);
        let new = origin("south", next, 2);
        let east = origin("east", first, 5);
        let marks = Refusals::default();
        marks.remember(&old, no_recipient());
        marks.remember(&east, no_recipient());
        assert_eq!(marks.previous(&old).unwrap().code, code::NOT_FOUND);
        assert!(marks.previous(&new).is_none());
        marks.remember(&new, no_recipient());
        assert!(marks.previous(&old).is_none());
        assert_eq!(
            marks.previous(&origin("south", next, 1)).unwrap().code,
            code::REFUSED
        );
        assert_eq!(marks.previous(&new).unwrap().code, code::NOT_FOUND);
        assert_eq!(marks.previous(&east).unwrap().code, code::NOT_FOUND);
        assert_eq!(marks.marks.lock().unwrap().len(), 2);
    }

    #[test]
    fn the_door_warns_but_does_not_bind_until_boot_recovery_finishes() {
        use std::sync::mpsc;
        let bound = Duration::from_secs(30);
        let (release, wait) = mpsc::channel();
        let recovery = Recovery::start(move || wait.recv().unwrap()).unwrap();
        let (warn, warned) = mpsc::channel();
        let (bind, listening) = mpsc::channel();
        let door = thread::spawn(move || {
            // Simulate a warning already due; recovery itself still waits for an explicit event.
            after_boot(
                Some(recovery),
                Duration::ZERO,
                || warn.send(()).unwrap(),
                || {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    bind.send(listener).unwrap();
                },
            );
        });
        warned.recv_timeout(bound).unwrap();
        assert!(matches!(
            listening.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        release.send(()).unwrap();
        let listener = listening.recv_timeout(bound).unwrap();
        assert!(TcpStream::connect(listener.local_addr().unwrap()).is_ok());
        door.join().unwrap();
        assert_eq!(warned.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn only_list_and_deliver_are_in_the_peer_table() {
        let home = tempfile::tempdir().unwrap();
        let d = daemon(home.path());
        assert_eq!(
            answered(&d, r#"{"method":"list","params":{}}"#),
            json!({"result": {"agents": []}})
        );
        assert_eq!(
            answered(&d, r#"{"method":"deliver","params":{}}"#)["error"]["code"],
            "invalid_params"
        );
        // Every method the local table has, and a few it does not.
        for method in [
            "start",
            "stop",
            "restart",
            "send",
            "send.as",
            "send.fyi",
            "history",
            "history.image",
            "history.file",
            "status",
            "me",
            "seat.new",
            "seat.rm",
            "person.add",
            "schedule.add",
            "channel.start",
            "update.install",
            "usage",
            "version",
            "trace",
            "interrupt",
            "seen",
            "quiet",
            "peer.list",
            "LIST",
            "list ",
            "",
        ] {
            let request = json!({"method": method, "params": {}}).to_string();
            assert_eq!(
                answered(&d, &request),
                json!({"error": {"code": "unknown_method", "message": "unknown method"}}),
                "{method}"
            );
        }
    }

    #[test]
    fn a_request_is_read_strictly_and_what_is_wrong_with_it_is_an_answer() {
        let home = tempfile::tempdir().unwrap();
        let d = daemon(home.path());
        for request in [
            "",
            "{}",
            "not json",
            r#"{"method":"list"}"#,
            r#"{"method":"list","params":{},"x":1}"#,
            r#"{"method":"list","params":{}} {}"#,
            r#"["list",{}]"#,
        ] {
            assert_eq!(
                answered(&d, request),
                json!({"error": {"code": "invalid_params", "message": "not a request"}}),
                "{request}"
            );
        }
        assert_eq!(
            answered(&d, r#"{"method":"list","params":{"extra":true}}"#),
            json!({"result": {"agents": []}})
        );
        for params in ["[]", "null", "1"] {
            let request = format!(r#"{{"method":"list","params":{params}}}"#);
            assert_eq!(
                answered(&d, &request),
                json!({"error": {"code": "invalid_params", "message": "list parameters must be an object"}}),
                "{request}"
            );
        }
    }

    #[test]
    fn only_a_failure_of_the_listener_itself_ends_it() {
        let os = io::Error::from_raw_os_error;
        // What Linux passes on from the connection that was next, and a caller that gave up.
        for errno in [
            libc::ENETDOWN,
            libc::EPROTO,
            libc::ENOPROTOOPT,
            libc::EHOSTDOWN,
            libc::ENONET,
            libc::EHOSTUNREACH,
            libc::EOPNOTSUPP,
            libc::ENETUNREACH,
            libc::EPERM,
            libc::ECONNABORTED,
            libc::EINTR,
            libc::EAGAIN,
        ] {
            assert_eq!(failure(&os(errno)), Failure::ThatCall, "{}", os(errno));
        }
        for errno in [libc::EMFILE, libc::ENFILE, libc::ENOBUFS, libc::ENOMEM] {
            assert_eq!(failure(&os(errno)), Failure::NoRoom, "{}", os(errno));
        }
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EFAULT] {
            assert_eq!(failure(&os(errno)), Failure::Listener, "{}", os(errno));
        }
        let made_up = io::Error::other("no errno");
        assert_eq!(failure(&made_up), Failure::Listener);
    }

    #[test]
    fn a_call_is_from_a_peer_by_its_ip_alone() {
        let east = Peer {
            name: "east".parse().unwrap(),
            address: "[::ffff:127.0.0.2]:7413".parse().unwrap(),
            ..south()
        };
        let federation = Federation {
            name: "north".parse().unwrap(),
            listen: "127.0.0.1:7411".parse().unwrap(),
            peers: vec![south(), east],
            off: Vec::new(),
        };
        let from = |ip: &str| a_peers_address(&federation, ip.parse().unwrap());
        assert!(from("127.0.0.1") && from("::ffff:127.0.0.1"));
        assert!(from("127.0.0.2") && from("::ffff:127.0.0.2"));
        assert!(!from("127.0.0.3") && !from("::1") && !from("10.0.0.1"));
        // Which peer's it is, is asked again once the caller has named itself.
        let [south, east] = federation.peers.as_slice() else {
            panic!("not two peers");
        };
        let two: IpAddr = "127.0.0.2".parse().unwrap();
        assert!(calls_from(east, two) && !calls_from(south, two));
    }

    #[test]
    fn the_answer_that_stands_in_for_one_that_cannot_be_written_is_an_answer() {
        let answer: Answer = serde_json::from_slice(NO_ANSWER).unwrap();
        assert!(matches!(answer, Answer::Error(error) if error.code == code::INTERNAL));
    }

    #[test]
    fn a_few_refused_calls_a_minute_are_logged_and_the_rest_counted() {
        let start = Instant::now();
        let mut quiet = Quiet::calls();
        quiet.since = start;
        let mut logged = 0;
        for _ in 0..100 {
            logged += quiet.lines(start, || "closed".to_owned()).len();
        }
        assert_eq!(logged, LOGGED_A_MINUTE as usize);
        let later = start + Duration::from_secs(60);
        assert_eq!(
            quiet.lines(later, || "closed".to_owned()),
            [
                "the peer door closed 95 more calls that are not logged",
                "closed"
            ]
        );
        // A quiet minute leaves nothing to count.
        let much_later = later + Duration::from_secs(60);
        assert_eq!(quiet.lines(much_later, || "closed".to_owned()), ["closed"]);

        // The asking of peers counts its own, in its own words.
        let mut quiet = Quiet::asks();
        quiet.since = start;
        for _ in 0..7 {
            quiet.lines(start, || "no list".to_owned());
        }
        assert_eq!(
            quiet.lines(later, || "no list".to_owned()),
            [
                "peers gave no list 2 more times that are not logged",
                "no list"
            ]
        );
    }
}

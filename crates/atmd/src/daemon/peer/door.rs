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
use super::wire::{Stop, Wire};
use super::Live;
use crate::daemon::{read, Daemon};
use atm_protocol::{code, WireError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How long the door waits after an accept that failed for a reason of this machine (no descriptors left).
const ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// How many lines of one kind are logged in one minute. The rest are counted.
const LOGGED_A_MINUTE: u32 = 5;

/// Whether the door listens, for `peer.list` and the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Door {
    Listening,
    /// Not listening, and why.
    Closed(String),
}

/// A request as a peer sends it, inside the request box.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Asked {
    pub method: String,
    pub params: Value,
}

/// What a peer gets back, inside the reply box.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Answer {
    Result(Value),
    Error(WireError),
}

/// The result of `list`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Listed {
    pub agents: Vec<Row>,
}

/// One running agent a peer may reach: its name and its summary, and nothing else. This is the door's own
/// type, never a local one: what crosses to another install is closed by default, like the table, and a
/// field added to the local list stays here until it is added here on purpose.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub name: String,
    pub summary: String,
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
pub(super) fn start(d: Arc<Daemon>, live: Arc<Live>) -> io::Result<()> {
    thread::Builder::new()
        .name("peer-door".into())
        .spawn(move || listen(&d, &live))
        .map(|_| ())
}

fn listen(d: &Arc<Daemon>, live: &Arc<Live>) {
    let address = live.federation.listen;
    loop {
        // The standard library never sets SO_REUSEPORT: an address another process listens on is refused.
        match TcpListener::bind(address) {
            Ok(listener) => {
                live.set_door(Door::Listening);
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
    if let Err(shut) = serve(d, &live.federation, stream, source, live.limits.exchange) {
        // The names in `shut` passed the name check when the first line was read: at most 64 characters of
        // letters, digits, '.', '_' and '-'. Nothing else of what the caller sent is said.
        live.note_refused(|| format!("the peer door closed a call from {}: {shut}", source.ip()));
    }
}

fn serve(
    d: &Daemon,
    federation: &Federation,
    stream: TcpStream,
    source: SocketAddr,
    limit: Duration,
) -> Result<(), Shut> {
    let (mut wire, peer, request, sealer) = admit(federation, stream, source.ip(), limit)?;
    // The request opened under this peer's key. From here on: one answer, one seal, one write.
    let reply = answer(d, peer, &request);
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
    // The handshake's check of the peer's tailnet login belongs here. It is not built yet.
    // The keys are bound to the names of this install's settings, which the first line only chose.
    let (second, keys) = hello.answer(&peer.key, peer.name.as_str(), federation.name.as_str())?;
    // The one thing written before a request opens: a nonce, which proves nothing and tells nothing.
    wire.write_line(&second)?;
    let (request, sealer) = keys.open(&wire.read_line(LINE)?)?;
    Ok((wire, peer, request, sealer))
}

/// The reply to an opened request, as the bytes to seal. It never fails: what cannot be done is an error
/// inside the reply.
fn answer(d: &Daemon, peer: &Peer, request: &[u8]) -> Vec<u8> {
    let answer = match strict::<Asked>(request) {
        Ok(asked) => match table(d, peer, &asked.method, asked.params) {
            Ok(result) => Answer::Result(result),
            Err(error) => Answer::Error(error),
        },
        Err(_) => Answer::Error(WireError::new(code::INVALID_PARAMS, "not a request")),
    };
    serde_json::to_vec(&answer).unwrap_or_else(|_| NO_ANSWER.to_vec())
}

/// The requests of a peer: a table of its own. A method that is not named here is unknown and does nothing,
/// whatever the local table knows by that name.
fn table(d: &Daemon, peer: &Peer, method: &str, params: Value) -> Result<Value, WireError> {
    match method {
        "list" => {
            if !params.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(WireError::new(
                    code::INVALID_PARAMS,
                    "list takes no parameters",
                ));
            }
            serde_json::to_value(list(d, peer))
                .map_err(|error| WireError::new(code::INTERNAL, error.to_string()))
        }
        _ => Err(WireError::new(code::UNKNOWN_METHOD, "unknown method")),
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

    /// For the peers that were reached and gave no list.
    pub(super) fn asks() -> Self {
        Self::new(|asks| format!("peers gave no list {asks} more times that are not logged"))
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
        }
    }

    fn answered(d: &Daemon, request: &str) -> Value {
        serde_json::from_slice(&answer(d, &south(), request.as_bytes())).unwrap()
    }

    #[test]
    fn list_is_the_one_request_of_the_table() {
        let home = tempfile::tempdir().unwrap();
        let d = daemon(home.path());
        assert_eq!(
            answered(&d, r#"{"method":"list","params":{}}"#),
            json!({"result": {"agents": []}})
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
            "deliver",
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
        for params in ["{\"all\":true}", "[]", "null", "1"] {
            let request = format!(r#"{{"method":"list","params":{params}}}"#);
            assert_eq!(
                answered(&d, &request),
                json!({"error": {"code": "invalid_params", "message": "list takes no parameters"}}),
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

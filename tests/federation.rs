//! Federation: the peer door, merged list, and messages. Private daemons on loopback ports the test picks;
//! never a live atm, never another machine.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atm_cli::client;
use atm_core::limits::MAX_BODY;
use atm_core::message::Message;
use atm_core::registry::Record;
use atmd::daemon::peer::handshake::{Calling, Hello, PairKey};
use atmd::launcher::{Report, Spec};
use atmd::procid::{self, Held};
use atmd::registry::Registry;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use support::{agent_id, launch, launch_scripted, Sandbox};

/// How long a test waits for something that must happen. Generous: it is a bound, never a measure.
const WAIT: Duration = Duration::from_secs(30);
/// For tests that observe background refreshes rather than the startup ask alone.
const REFRESH: &[(&str, &str)] = &[("ATM_CORE_PEER_ASK_AGAIN_MS", "50")];

const NORTH_SOUTH: [u8; 32] = [1; 32];
const NORTH_EAST: [u8; 32] = [2; 32];

const RAW_REQUEST: &str = r#"import os, socket, sys
with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(os.environ["ATM_CORE_HOME"] + "/run/atmd.sock")
    params = sys.argv[2] if len(sys.argv) > 2 else "{}"
    sock.sendall(('{"id":"1","method":"%s","params":%s}\n' % (sys.argv[1], params)).encode())
    print(sock.makefile().readline().strip())
"#;

/// Reserves a loopback port with a non-listening `SO_REUSEADDR` socket until dropped.
///
/// Keeping the port in the kernel's bind table without `listen()` stops concurrent `bind(0)` and
/// ephemeral `connect()` calls from stealing it before a daemon binds or across restarts, while
/// still returning `ECONNREFUSED` when no daemon listens and letting `atmd`'s `TcpListener::bind`
/// (which sets `SO_REUSEADDR`) bind and rebind cleanly.
struct ReservedPort {
    _socket: OwnedFd,
    port: u16,
}

impl ReservedPort {
    fn bind() -> Self {
        let addr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from(Ipv4Addr::LOCALHOST).to_be(),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: `sockaddr_in` is plain old data; zeroing initializes all fields including padding.
        let mut bound: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: `fd` is wrapped in `OwnedFd` immediately; stack structs outlive each syscall.
        let (socket, port) = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            let socket = OwnedFd::from_raw_fd(fd);
            let yes: libc::c_int = 1;
            assert_eq!(
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_REUSEADDR,
                    std::ptr::from_ref(&yes).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                ),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::bind(fd, std::ptr::from_ref(&addr).cast(), len),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            assert_eq!(
                libc::getsockname(fd, std::ptr::from_mut(&mut bound).cast(), &mut len),
                0,
                "{}",
                std::io::Error::last_os_error()
            );
            (socket, u16::from_be(bound.sin_port))
        };
        assert_ne!(port, 0);
        Self {
            _socket: socket,
            port,
        }
    }

    fn port(&self) -> u16 {
        self.port
    }
}

/// A sandbox paired with port reservations that must stay held while it lives.
struct Node {
    sb: Sandbox,
    ports: Vec<ReservedPort>,
}

impl Node {
    fn new(sb: Sandbox, ports: Vec<ReservedPort>) -> Self {
        Self { sb, ports }
    }

    fn port(&self) -> u16 {
        self.ports[0].port()
    }
}

impl std::ops::Deref for Node {
    type Target = Sandbox;

    fn deref(&self) -> &Sandbox {
        &self.sb
    }
}

/// A peer as one install's config names it.
struct Peer<'a> {
    name: &'a str,
    address: String,
    /// The `reach` line's value, as TOML.
    reach: &'a str,
    key: Option<[u8; 32]>,
}

impl<'a> Peer<'a> {
    fn at(name: &'a str, port: u16, key: [u8; 32]) -> Self {
        Self {
            name,
            address: format!("127.0.0.1:{port}"),
            reach: "\"all\"",
            key: Some(key),
        }
    }

    fn reach(mut self, reach: &'a str) -> Self {
        self.reach = reach;
        self
    }

    fn address(mut self, address: &str) -> Self {
        self.address = address.to_owned();
        self
    }
}

/// Writes `sb`'s `[federation]` section and its peers' key files.
fn federate(sb: &Sandbox, name: &str, listen: u16, peers: &[Peer]) {
    let mut config = format!("[federation]\nname = \"{name}\"\nlisten = \"127.0.0.1:{listen}\"\n");
    for peer in peers {
        config.push_str(&format!(
            "\n[[federation.peer]]\nname = \"{}\"\naddress = \"{}\"\nreach = {}\n",
            peer.name, peer.address, peer.reach
        ));
        if let Some(key) = peer.key {
            write_key(sb, peer.name, &STANDARD.encode(key), 0o600);
        }
    }
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(sb.paths.config(), config).unwrap();
}

fn write_key(sb: &Sandbox, peer: &str, text: &str, mode: u32) {
    let path = sb.paths.peer_key(&peer.parse().unwrap());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

#[derive(Default)]
struct DaemonLog {
    text: String,
    closed: bool,
}

struct Atmd {
    process: support::Atmd,
    log: Arc<(Mutex<DaemonLog>, Condvar)>,
}

impl Atmd {
    fn capture(mut process: support::Atmd) -> Self {
        let log = Arc::<(Mutex<DaemonLog>, Condvar)>::default();
        let writer = Arc::clone(&log);
        let stderr = process.child.stderr.take().unwrap();
        thread::spawn(move || {
            let (state, changed) = &*writer;
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut state = state.lock().unwrap();
                state.text.push_str(&line);
                state.text.push('\n');
                changed.notify_all();
            }
            state.lock().unwrap().closed = true;
            changed.notify_all();
        });
        Self { process, log }
    }

    fn wait_log(&self, what: &str, ready: impl Fn(&DaemonLog) -> bool) -> String {
        let (state, changed) = &*self.log;
        let (state, _) = changed
            .wait_timeout_while(state.lock().unwrap(), WAIT, |state| {
                !state.closed && !ready(state)
            })
            .unwrap();
        assert!(ready(&state), "no {what} in daemon log:\n{}", state.text);
        state.text.clone()
    }

    fn line(&self, prefix: &str) {
        self.wait_log(prefix, |log| {
            log.text.lines().any(|line| line.starts_with(prefix))
        });
    }

    fn listening(&self) {
        let _ = self.listening_port();
    }

    fn listening_port(&self) -> u16 {
        let prefix = "atmd: the peer door listens on ";
        let log = self.wait_log(prefix, |log| {
            log.text.lines().any(|line| line.starts_with(prefix))
        });
        log.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
            .map(|addr| addr.port())
            .unwrap_or_else(|| panic!("no listening address in daemon log:\n{log}"))
    }
}

/// Starts `sb`'s daemon and, when `[federation]` is configured, waits for the door to bind.
/// By default, the asker runs at startup but not again during the test. Tests that observe refreshes
/// opt in, so other tests can control when an inbound list wakes a held shipper.
fn start(sb: &Sandbox, env: &[(&str, &str)]) -> Atmd {
    start_from(sb, Path::new(env!("CARGO_BIN_EXE_atmd")), env, true)
}

/// Starts `sb`'s daemon and waits only for the door's first state change, for tests that
/// deliberately hold the port, refuse the config section, or gate boot recovery.
fn start_unready(sb: &Sandbox, env: &[(&str, &str)]) -> Atmd {
    start_from(sb, Path::new(env!("CARGO_BIN_EXE_atmd")), env, false)
}

fn start_from(sb: &Sandbox, exe: &Path, env: &[(&str, &str)], wait_listening: bool) -> Atmd {
    let mut all = vec![
        ("ATM_CORE_PEER_BIND_AGAIN_MS", "20"),
        ("ATM_CORE_PEER_ASK_AGAIN_MS", "3600000"),
        // Observe a hold, then send a real keyed list to end the pause. Never wait for the timer.
        ("ATM_CORE_PEER_SHIP_AGAIN_MS", "3600000"),
    ];
    all.extend_from_slice(env);
    let daemon = Atmd::capture(sb.atmd_from(exe, &all));
    if fs::read_to_string(sb.paths.config())
        .is_ok_and(|text| text.lines().any(|line| line.trim() == "[federation]"))
    {
        if wait_listening {
            daemon.listening();
        } else {
            daemon.wait_log("initial peer door state", |log| {
                log.text.lines().any(|line| {
                    line.starts_with("atmd: the peer door listens on ")
                        || line.starts_with("atmd: the peer door is not listening on ")
                        || line.starts_with("atmd: federation is off: ")
                })
            });
        }
    }
    daemon
}

/// `peer.list`, as the owner.
fn peer_list(sb: &Sandbox) -> Value {
    sb.call("peer.list", json!({})).unwrap()
}

/// Checks both the socket readiness reported by `start` and the owner's view of it.
fn listening(sb: &Sandbox) {
    let door = &peer_list(sb)["door"];
    assert_eq!(door["listening"], true, "{door}");
}

/// What `peer.list` says of the one peer `name`.
fn peer_state(sb: &Sandbox, name: &str) -> Value {
    let list = peer_list(sb);
    let peers = list["peers"].as_array().unwrap();
    let mut found = peers.iter().filter(|peer| peer["name"] == name);
    let peer = found
        .next()
        .unwrap_or_else(|| panic!("no {name} in {list}"));
    assert!(found.next().is_none(), "{list}");
    peer.clone()
}

fn wait_peer(sb: &Sandbox, name: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let peer = peer_state(sb, name);
        if ready(&peer) {
            return peer;
        }
        assert!(Instant::now() < deadline, "waiting for {name}: {peer}");
        thread::yield_now();
    }
}

fn wait_state(sb: &Sandbox, name: &str, state: &str) -> Value {
    wait_peer(sb, name, |peer| peer["state"] == state)
}

/// A real clock event, so two samples cannot get the same millisecond by accident.
fn clock_passed(since: u64) {
    let next = since + 1;
    let timer = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: (next / 1000).try_into().unwrap(),
            tv_nsec: ((next % 1000) * 1_000_000).try_into().unwrap(),
        },
    };
    // SAFETY: create and own a timer fd; `timer` and the null optional old value are valid for settime.
    let mut clock = unsafe {
        let fd = libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let clock = fs::File::from_raw_fd(fd);
        assert_eq!(
            libc::timerfd_settime(fd, libc::TFD_TIMER_ABSTIME, &timer, std::ptr::null_mut()),
            0
        );
        clock
    };
    readable(&clock, Instant::now() + WAIT);
    clock.read_exact(&mut [0; 8]).unwrap();
}

fn readable(file: &impl AsRawFd, deadline: Instant) {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out waiting for fd {}",
            file.as_raw_fd()
        );
        let mut poll = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `file` owns the fd, and `poll` points to one live entry.
        let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis().try_into().unwrap()) };
        if ready < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        assert_eq!(ready, 1, "timed out waiting for fd {}", file.as_raw_fd());
        assert_ne!(poll.revents & libc::POLLIN, 0, "poll: {}", poll.revents);
        return;
    }
}

/// Wait for a fixture's file creation or atomic rename, without polling the filesystem.
fn wait_file(path: &Path) {
    wait_file_until(path, || path.exists());
}

fn wait_file_until(path: &Path, ready: impl Fn() -> bool) {
    let parent = std::ffi::CString::new(path.parent().unwrap().as_os_str().as_bytes()).unwrap();
    // SAFETY: `parent` is a valid C string and `watch` owns the watch descriptor.
    let mut watch = unsafe {
        let fd = libc::inotify_init1(libc::IN_CLOEXEC);
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        let watch = fs::File::from_raw_fd(fd);
        assert!(
            libc::inotify_add_watch(
                fd,
                parent.as_ptr(),
                libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MODIFY
            ) >= 0
        );
        watch
    };
    let deadline = Instant::now() + WAIT;
    while !ready() {
        readable(&watch, deadline);
        assert!(watch.read(&mut [0; 4096]).unwrap() > 0);
    }
}

/// A seat with a summary and an agent running in it.
fn seated(sb: &Sandbox, name: &str, summary: &str) {
    sb.call("seat.new", json!({"name": name, "summary": summary}))
        .unwrap();
    launch(sb, name, &[]);
}

/// Two installs paired with each other, not started. `north` lets `south` reach what `north_reach` says,
/// and the other way round.
struct Pair {
    north: Node,
    south: Node,
}

fn pair(north_reach: &str, south_reach: &str, south_key: [u8; 32]) -> Pair {
    let (north, south) = (Sandbox::new(), Sandbox::new());
    let (north_port, south_port) = (ReservedPort::bind(), ReservedPort::bind());
    federate(
        &north,
        "north",
        north_port.port(),
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach(north_reach)],
    );
    federate(
        &south,
        "south",
        south_port.port(),
        &[Peer::at("north", north_port.port(), south_key).reach(south_reach)],
    );
    Pair {
        north: Node::new(north, vec![north_port]),
        south: Node::new(south, vec![south_port]),
    }
}

/// One raw connection to a door: what the test sends, and every byte the listener wrote.
struct Call {
    stream: TcpStream,
    received: Vec<u8>,
}

impl Call {
    /// Connects to a door whose listener is ready.
    fn to(port: u16) -> Self {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        Self {
            stream,
            received: Vec::new(),
        }
    }

    /// Connects from `source`, another loopback address than the one every other call comes from.
    fn from(source: Ipv4Addr, port: u16) -> Self {
        let address = |ip: Ipv4Addr, port: u16| libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from(ip).to_be(),
            },
            sin_zero: [0; 8],
        };
        let size = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        // SAFETY: a new socket, owned by `stream` from the next line on; `bind` and `connect` read one
        // `sockaddr_in` each, which outlives the call.
        let stream = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            let stream = TcpStream::from_raw_fd(fd);
            let local = address(source, 0);
            let bound = libc::bind(fd, std::ptr::from_ref(&local).cast(), size);
            assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
            let remote = address(Ipv4Addr::LOCALHOST, port);
            let connected = libc::connect(fd, std::ptr::from_ref(&remote).cast(), size);
            assert_eq!(connected, 0, "{}", std::io::Error::last_os_error());
            stream
        };
        assert_eq!(stream.local_addr().unwrap().ip(), source);
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        Self {
            stream,
            received: Vec::new(),
        }
    }

    /// Sends one line. The listener may have closed already: that is for the reads to show.
    fn send(&mut self, line: &[u8]) {
        let _ = self.stream.write_all(&[line, b"\n"].concat());
    }

    /// The listener's next line, or `None` once it has closed.
    fn line(&mut self) -> Option<Vec<u8>> {
        let start = self.received.len();
        loop {
            if let Some(end) = self.received[start..].iter().position(|&b| b == b'\n') {
                return Some(self.received[start..start + end].to_vec());
            }
            if !self.read() {
                return None;
            }
        }
    }

    /// Reads until the listener closes. Everything it wrote on this connection.
    fn closed(mut self) -> Vec<u8> {
        while self.read() {}
        self.received
    }

    /// Reads once. False when the listener has closed (a reset is a close with our bytes unread).
    fn read(&mut self) -> bool {
        let mut chunk = [0; 4096];
        match self.stream.read(&mut chunk) {
            Ok(0) => false,
            Ok(count) => {
                self.received.extend_from_slice(&chunk[..count]);
                true
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                ) =>
            {
                false
            }
            Err(error) => panic!("the listener neither answered nor closed: {error}"),
        }
    }
}

/// The connector's side of one exchange, with these names and this key. `Ok`: the reply that opened.
/// `Err`: every byte the listener wrote before it closed without a reply.
fn ask(port: u16, from: &str, to: &str, key: [u8; 32], request: &str) -> Result<Value, Vec<u8>> {
    exchange(Call::to(port), from, to, key, request)
}

/// The same on a connection that is already made.
fn exchange(
    mut call: Call,
    from: &str,
    to: &str,
    key: [u8; 32],
    request: &str,
) -> Result<Value, Vec<u8>> {
    let (calling, first) = Calling::new(from, to).unwrap();
    call.send(&first);
    let Some(second) = call.line() else {
        return Err(call.closed());
    };
    let keys = calling.keys(&PairKey::new(key), &second).unwrap();
    let (third, opener) = keys.seal(request.as_bytes()).unwrap();
    call.send(&third);
    let Some(fourth) = call.line() else {
        return Err(call.closed());
    };
    let reply = opener
        .open(&fourth)
        .expect("the listener's reply did not open");
    let all = call.closed();
    assert_eq!(
        all.iter().filter(|&&byte| byte == b'\n').count(),
        2,
        "more than a nonce and a reply"
    );
    Ok(serde_json::from_slice(&reply).unwrap())
}

const LIST: &str = r#"{"method":"list","params":{}}"#;

const SENDER_STORE: &str = "0123456789abcdef0123456789abcdef";

fn incoming(from: &str, to: &str, number: u64) -> Value {
    json!({"store": SENDER_STORE, "number": number, "from": from, "to": to,
           "body": "say received", "sent_at": 42})
}

fn deliver(port: u16, params: &Value) -> Value {
    let request = json!({"method": "deliver", "params": params}).to_string();
    ask(port, "south", "north", NORTH_SOUTH, &request).unwrap()
}

fn stored(sb: &Sandbox) -> Vec<Message> {
    fs::read_to_string(sb.paths.log())
        .unwrap()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

const WHOIS_REFUSAL: &str =
    "the calling device is not owned by the tailnet login this install expects";
const LOGIN_REACH: &str = "\"all\"\nlogin = \"ada@example.org\"";

fn whois_stub(sb: &Sandbox, body: &str) -> PathBuf {
    let bin = sb.dir.path().join("bin");
    let stub = bin.join("tailscale");
    support::write_executable(&stub, format!("#!/bin/sh\n{body}\n").as_bytes(), 0o700);
    bin
}

fn refused_login() -> Value {
    json!({"error":{"code":"refused","message":WHOIS_REFUSAL}})
}

fn retry_login() -> Value {
    json!({"error":{"code":"caller_check_failed","message":"could not check the calling device's tailnet login"}})
}

#[test]
fn a_peer_login_is_checked_on_every_authenticated_call_and_only_for_an_enabled_link() {
    let sb = Sandbox::new();
    let south_port = ReservedPort::bind();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    let bin = whois_stub(
        &sb,
        r#"
printf '%s\n' "$*" >> "$WHOIS_MARK"
[ "$#" = 3 ] && [ "$1" = whois ] && [ "$2" = --json ] && [ "$3" = 127.0.0.1 ] || exit 90
IFS= read -r reply < "$WHOIS_INPUT" || exit 91
[ "$reply" != fail ] || { printf '%s\n' 'peer not found' >&2; exit 1; }
printf '%s\n' "$reply"
"#,
    );
    let mark = sb.dir.path().join("whois.mark");
    let input = sb.dir.path().join("whois.input");
    let daemon = start(
        &sb,
        &[
            ("PATH", bin.to_str().unwrap()),
            ("WHOIS_MARK", mark.to_str().unwrap()),
            ("WHOIS_INPUT", input.to_str().unwrap()),
        ],
    );
    let port = daemon.listening_port();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let attempt = |n| deliver(port, &incoming("reviewer", &owner, n));
    let next = |reply| fs::write(&input, format!("{reply}\n")).unwrap();

    // Unauthenticated callers can fill their own log budget, but not the lookup failure budget.
    for _ in 0..12 {
        let nonce_only = ask(port, "south", "north", NORTH_EAST, LIST).unwrap_err();
        assert_eq!(nonce_only.iter().filter(|&&byte| byte == b'\n').count(), 1);
    }
    assert!(!mark.exists());
    ok_atm(&sb, &["peer", "off", "south"]);
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["error"]["code"],
        "off"
    );
    assert!(!mark.exists());
    ok_atm(&sb, &["peer", "on", "south"]);

    next(r#"{"Node":{"Tags":[]},"UserProfile":{"LoginName":"ADA@Example.org"},"CapMap":null}"#);
    assert_eq!(attempt(1)["result"]["taken"], "stored");
    assert_eq!(stored(&sb).len(), 1);
    for (i, (reply, expected)) in [
        (
            r#"{"Node":{},"UserProfile":{"LoginName":"wrong@example.org"}}"#,
            refused_login(),
        ),
        (
            r#"{"Node":{"Tags":["tag:worker"]},"UserProfile":{"LoginName":"ada@example.org"}}"#,
            refused_login(),
        ),
        (
            r#"{"UserProfile":{"LoginName":"ada@example.org"}}"#,
            retry_login(),
        ),
        ("fail", retry_login()),
        ("stray private output", retry_login()),
    ]
    .into_iter()
    .enumerate()
    {
        next(reply);
        assert_eq!(attempt(2 + i as u64), expected);
        assert_eq!(stored(&sb).len(), 1);
    }
    let log = daemon.wait_log(
        "authenticated login mismatch despite wrong-key calls",
        |log| log.text.contains("the peer door refused tailnet login for 'south': the calling device's login did not match"),
    );
    assert!(
        !log.contains("wrong@example.org")
            && !log.contains("peer not found")
            && !log.contains("stray private output")
    );
    assert_eq!(
        fs::read_to_string(mark).unwrap(),
        "whois --json 127.0.0.1\n".repeat(6)
    );
}

#[test]
fn a_peer_without_a_login_never_runs_whois_but_a_configured_login_requires_it() {
    let sb = Sandbox::new();
    let south_port = ReservedPort::bind();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH)],
    );
    let mark = sb.dir.path().join("whois.mark");
    let bin = whois_stub(&sb, r#"printf 'called\n' >> "$WHOIS_MARK"; exit 1"#);
    let env = [
        ("PATH", bin.to_str().unwrap()),
        ("WHOIS_MARK", mark.to_str().unwrap()),
    ];
    let daemon = start(&sb, &env);
    let port = daemon.listening_port();
    assert!(ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"].is_object());
    assert!(!mark.exists());
    drop(daemon);

    fs::remove_file(bin.join("tailscale")).unwrap();
    // Port 0 gives the restarted daemon a fresh OS-assigned port without rebinding the prior one.
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    let daemon = start(&sb, &env);
    let port = daemon.listening_port();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    assert_eq!(
        deliver(port, &incoming("reviewer", &owner, 1)),
        retry_login()
    );
    assert!(stored(&sb).is_empty());
    daemon.wait_log("missing whois command", |log| {
        log.text.contains("could not run tailscale whois")
    });
}

#[test]
fn a_slow_tailnet_lookup_is_reaped_and_keeps_delivery_retryable() {
    let sb = Sandbox::new();
    let south_port = ReservedPort::bind();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    let gate = sb.dir.path().join("lookup.gate");
    let name = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
    // SAFETY: name is a C string valid for the call.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let mark = sb.dir.path().join("lookup.pid");
    let bin = whois_stub(
        &sb,
        r#"
printf 'pid: %s\n' "$$" >> "$FAKE_LOG"
printf '%s\n' "$$" > "$WHOIS_MARK"
IFS= read -r pending < "$WHOIS_GATE"
"#,
    );
    let daemon = start(
        &sb,
        &[
            ("PATH", bin.to_str().unwrap()),
            ("WHOIS_MARK", mark.to_str().unwrap()),
            ("WHOIS_GATE", gate.to_str().unwrap()),
        ],
    );
    let port = daemon.listening_port();
    thread::scope(|scope| {
        let owner = format!("@{}", atmd::procid::own_login().unwrap());
        let calling = scope.spawn(move || deliver(port, &incoming("reviewer", &owner, 1)));
        let pid = |buf: &[u8]| std::str::from_utf8(buf).ok()?.trim().parse::<u32>().ok();
        wait_file_until(&mark, || {
            fs::read(&mark).is_ok_and(|buf| pid(&buf).is_some())
        });
        let child = pid(&fs::read(mark).unwrap()).unwrap();
        assert_eq!(calling.join().unwrap(), retry_login());
        assert!(
            !PathBuf::from(format!("/proc/{child}")).exists(),
            "whois child was not reaped"
        );
    });
    assert!(stored(&sb).is_empty());
    daemon.wait_log("whois deadline", |log| {
        log.text.contains("the peer door could not check tailnet login for 'south': tailscale whois exceeded its lookup deadline")
    });
}

#[test]
fn a_temporary_whois_failure_holds_the_same_delivery_until_the_lookup_recovers() {
    let (north, south) = (Sandbox::new(), Sandbox::new());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    let ready = south.dir.path().join("lookup-ready");
    let bin = whois_stub(
        &south,
        r#"
if [ -f "$WHOIS_READY" ]; then
    printf '%s\n' '{"Node":{},"UserProfile":{"LoginName":"ada@example.org"}}'
else
    printf '%s\n' '{"UserProfile":{"LoginName":"ada@example.org"}}'
fi
"#,
    );
    let _south = start(
        &south,
        &[
            ("PATH", bin.to_str().unwrap()),
            ("WHOIS_READY", ready.to_str().unwrap()),
        ],
    );
    let north_daemon = start(&north, &[]);
    let mut there = follow(&south);
    let to = format!("@{}@south", atmd::procid::own_login().unwrap());
    ok_atm(&north, &["send", &to, "wait for lookup to recover"]);
    assert_eq!(
        wait_held(&north_daemon, &north, "south", "at_peer")["queue"]["waiting"],
        1
    );
    assert!(stored(&south).is_empty());
    assert!(!stored(&north).iter().any(|m| m.notice));
    wait_state(&north, "south", "refused");
    assert_eq!(
        peer_rows(&north, 0),
        ["south: refused (check tailnet login and peer log), 1 message waiting"]
    );
    fs::write(&ready, "").unwrap();
    assert!(ask(north_port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"].is_object());
    assert!(
        next_matching(&mut there, |m| m.body == "wait for lookup to recover")
            .origin
            .is_some()
    );
    assert_eq!(stored(&south).len(), 1);
    assert!(!stored(&north).iter().any(|m| m.notice));

    wait_peer(&north, "south", |peer| peer["queue"].is_null());
    fs::remove_file(ready).unwrap();
    let mut here = follow(&north);
    ok_atm(&north, &["send", &to, "lookup failed before off"]);
    wait_peer(&north, "south", |peer| {
        peer["queue"]["held"]["kind"] == "at_peer"
    });
    ok_atm(&south, &["peer", "off", "north"]);
    south_lists_north(&north);
    let notice = next_matching(&mut here, |m| m.notice);
    assert_eq!(
        notice.body,
        "south has switched this link off; not delivered"
    );
    assert_eq!(stored(&south).len(), 1);
}

#[test]
fn a_tailnet_refusal_ends_the_senders_wait_without_an_outbound_lookup() {
    let (north, south) = (Sandbox::new(), Sandbox::new());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH).reach(LOGIN_REACH)],
    );
    let mark = north.dir.path().join("outbound-lookup");
    let north_bin = whois_stub(&north, r#"printf 'called\n' >> "$WHOIS_MARK"; exit 1"#);
    let south_bin = whois_stub(
        &south,
        r#"printf '%s\n' '{"Node":{},"UserProfile":{"LoginName":"wrong@example.org"}}'"#,
    );
    let south_daemon = start(&south, &[("PATH", south_bin.to_str().unwrap())]);
    // Let south's startup ask miss, so north's lookup stub detects only an outbound lookup.
    wait_state(&south, "north", "unreachable");
    let _north = start(
        &north,
        &[
            ("PATH", north_bin.to_str().unwrap()),
            ("WHOIS_MARK", mark.to_str().unwrap()),
        ],
    );
    let to = format!("@{}@south", atmd::procid::own_login().unwrap());
    let reply = bounded_atm(&north, &["send", &to, "--blocker", "must be refused"]);
    assert_eq!(reply.status.code(), Some(1), "{reply:?}");
    assert!(String::from_utf8(reply.stdout)
        .unwrap()
        .contains("the other install refused the message"));
    assert!(stored(&north)
        .iter()
        .any(|m| m.notice && m.origin.is_none()));
    assert!(stored(&south).is_empty());
    assert!(!mark.exists());
    let refused = wait_peer(&north, "south", |peer| {
        peer["state"] == "refused" && peer["queue"].is_null()
    });
    let reason = "check tailnet login and peer log";
    assert_eq!(refused["reason"], reason);
    assert_eq!(peer_rows(&north, 0), [format!("south: refused ({reason})")]);
    assert_eq!(
        atm_list(&north, &["--json"])
            .iter()
            .map(|row| serde_json::from_str::<Value>(row).unwrap())
            .collect::<Vec<_>>(),
        [json!({"peer": "south", "state": "refused", "since": refused["since"], "reason": reason})]
    );
    south_daemon.wait_log("whois refusal", |log| {
        log.text.contains("login did not match")
    });
}

fn store_id(sb: &Sandbox) -> String {
    assert!(!sb.paths.messages().join("store-id").exists());
    let mut first = Vec::new();
    BufReader::new(fs::File::open(sb.paths.log()).unwrap())
        .read_until(b'\n', &mut first)
        .unwrap();
    assert!(first.ends_with(b"\n"));
    Sha256::new()
        .chain_update(b"atm-federation-store-v1\0")
        .chain_update(first)
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn deliver_validates_local_names_and_each_of_the_flag_pairs() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    for (key, value) in [
        ("from", json!("coder@south")),
        ("from", json!("@ada@south")),
        ("to", json!("builder@north")),
        ("to", json!("@ada@north")),
        ("from", json!("#group")),
        ("to", json!("#group")),
        ("store", json!(SENDER_STORE.to_uppercase())),
        ("store", json!("too short")),
        ("number", json!(0)),
        ("body", json!("")),
        ("body", json!("x".repeat(MAX_BODY + 1))),
        ("reply_to", json!(["north", SENDER_STORE, 1])),
    ] {
        let mut params = incoming("coder", "builder", 1);
        params[key] = value;
        assert_eq!(
            deliver(port, &params)["error"]["code"],
            "invalid_params",
            "{key}"
        );
    }
    for (left, right) in [
        ("fyi", "blocker"),
        ("fyi", "notice"),
        ("fyi", "final_text"),
        ("notice", "final_text"),
        ("blocker", "notice"),
        ("blocker", "final_text"),
    ] {
        let mut params = incoming("coder", "builder", 1);
        params[left] = json!(true);
        params[right] = json!(true);
        assert_eq!(
            deliver(port, &params)["error"]["code"],
            "invalid_params",
            "{left} + {right}"
        );
    }
    assert!(stored(&sb).is_empty());
    let mut params = incoming("@ada", "builder", 1);
    params["future_field"] = json!({"more": [1]});
    assert_eq!(
        deliver(port, &params),
        json!({"result": {"taken": "stored"}})
    );
    let messages = stored(&sb);
    let [m] = messages.as_slice() else {
        panic!("{messages:?}");
    };
    assert_eq!(m.from.to_string(), "@ada@south");
    assert_eq!(m.sent_at, Some(42));
    assert_eq!(m.origin.as_ref().unwrap().peer().as_str(), "south");
}

#[test]
fn a_peer_name_cannot_take_a_local_waiter_or_point_at_an_unrelated_message() {
    let south_port = ReservedPort::bind();
    let sb = Sandbox::scripted();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach("[\"builder\", \"absent\"]")],
    );
    launch_scripted(&sb, "builder", "claude");
    launch_scripted(&sb, "coder", "claude");
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let mut wait = client::open(
        &sb.paths.socket(),
        "send",
        json!({
            "to": "coder", "wait": true, "body": "gate held ; say local answer",
        }),
        WAIT,
    )
    .unwrap();
    let sent = wait.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(sent["id"], "m1");
    let missing = deliver(port, &incoming("coder", "absent", 1));
    let out_of_reach = deliver(port, &incoming("coder", "coder", 2));
    assert_eq!(missing["error"]["code"], "not_found");
    assert_eq!(missing, out_of_reach);
    let about = json!({"install": "north", "store": store_id(&sb), "number": 1});
    let owner = stored(&sb)[0].from.to_string();
    let mut impersonation = incoming("coder", &owner, 3);
    impersonation["reply_to"] = about.clone();
    impersonation["final_text"] = json!(true);
    assert_eq!(deliver(port, &impersonation)["result"]["taken"], "stored");
    let mut params = incoming("coder", "builder", 4);
    params["reply_to"] = about;
    params["final_text"] = json!(true);
    params["sent_at"] = json!(u64::MAX);
    assert_eq!(
        deliver(port, &params),
        json!({"result": {"taken": "stored"}})
    );
    let messages = stored(&sb);
    let to_owner = &messages[1];
    assert_eq!(to_owner.from.to_string(), "coder@south");
    assert_eq!(to_owner.to.to_string(), owner);
    assert_eq!(to_owner.reply_to, None);
    let remote = &messages[2];
    assert_eq!(remote.from.to_string(), "coder@south");
    assert_eq!(remote.to.to_string(), "builder");
    assert_eq!(remote.reply_to, None);
    assert_eq!(remote.sent_at, Some(remote.at));
    fs::write(sb.dir.path().join("held.release"), "").unwrap();
    let answer = wait.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(answer["reply"]["from"], "coder");
    assert_eq!(answer["reply"]["body"], "local answer");
}

#[test]
fn a_peer_can_send_to_the_owner_but_not_to_other_local_people() {
    let south_port = ReservedPort::bind();
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach("[]")],
    );
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    sb.call("person.add", json!({"name": "guest", "reach": ["builder"]}))
        .unwrap();
    let mut history = follow(&sb);
    assert_eq!(
        deliver(port, &incoming("coder", &owner, 1))["result"]["taken"],
        "stored"
    );
    let fresh = next_matching(&mut history, |m| m.body == "say received");
    assert_eq!(fresh.from.to_string(), "coder@south");
    assert_eq!(fresh.to.to_string(), owner);
    assert_eq!(fresh.reply_to, None);

    let sent = sb
        .call("send", json!({"reply_to": fresh.id, "body": "owner reply"}))
        .unwrap();
    assert_eq!(sent["id"], "m2");
    let about = json!({"install": "north", "store": store_id(&sb), "number": 2, "extra": 1});
    let mut params = incoming("coder", &owner, 2);
    params["reply_to"] = about.clone();
    params["body"] = json!("answer to the owner");
    params["final_text"] = json!(true);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let answer = next_final(&mut history, "answer to the owner");
    assert_eq!(answer.from.to_string(), "coder@south");
    assert_eq!(answer.to.to_string(), owner);
    assert_eq!(answer.reply_to.unwrap().to_string(), "m2");

    let mut other = incoming("@visitor", &owner, 3);
    other["reply_to"] = about;
    other["body"] = json!("another first message");
    assert_eq!(deliver(port, &other)["result"]["taken"], "stored");
    let other = next_matching(&mut history, |m| m.body == "another first message");
    assert_eq!(other.from.to_string(), "@visitor@south");
    assert_eq!(other.reply_to, None);

    let listed = deliver(port, &incoming("coder", "@guest", 4));
    let absent = deliver(port, &incoming("coder", "@not-a-person", 5));
    assert_eq!(listed["error"]["code"], "not_found");
    assert_eq!(listed, absent);
    assert_eq!(stored(&sb).len(), 4);
}

#[test]
fn the_owners_status_shows_remote_blockers_and_local_delivery_notices() {
    let remote = answering_with(NORTH_SOUTH, |request| {
        if request["method"] == "list" {
            json!({"result":{"agents":[]}})
        } else {
            json!({"error":{"code":"not_found","message":"no such recipient"}})
        }
    });
    let sb = Sandbox::scripted();
    federate(&sb, "north", 0, &[Peer::at("south", remote, NORTH_SOUTH)]);
    launch_scripted(&sb, "builder", "claude");
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut params = incoming("coder", &owner, 1);
    params["blocker"] = json!(true);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let status = || sb.call("status", json!({})).unwrap();
    assert_eq!(
        status()["peer_owed"],
        json!({"coder@south":{"unseen":1,"blocked":["m1"]}})
    );
    let line = ok_atm(&sb, &["status"]);
    assert!(
        line.contains("1 blocked on you") && line.contains("coder@south: 1 unseen"),
        "{line}"
    );
    for (with, up_to, code, message) in [
        ("coder@south", "m999", "not_found", "no message m999"),
        (
            "other@south",
            "m1",
            "invalid_params",
            "m1 is not in your conversation with other@south",
        ),
        (
            "coder@@south",
            "m999",
            "invalid_params",
            "bad address 'coder@@south'",
        ),
    ] {
        let Err(client::CallError::Daemon(error)) =
            sb.call("seen", json!({"with": with, "up_to": up_to}))
        else {
            panic!("expected a daemon error for {with} {up_to}");
        };
        assert_eq!(
            (error.code.as_str(), error.message.as_str()),
            (code, message)
        );
    }
    assert_eq!(
        sb.call("seen", json!({"with": "coder@south", "up_to": "m1"}))
            .unwrap()["unseen"],
        0
    );
    assert_eq!(
        status()["peer_owed"]["coder@south"]["blocked"],
        json!(["m1"])
    );

    let mut history = follow(&sb);
    sb.call("send", json!({"reply_to": "m1", "body": "owner reply"}))
        .unwrap();
    let failure = next_matching(&mut history, |m| m.notice);
    assert!(failure.origin.is_none());
    assert_eq!(failure.from.to_string(), "coder@south");
    assert_eq!(
        status()["peer_owed"],
        json!({"coder@south":{"unseen":1,"blocked":[]}})
    );

    // A local agent, even on the peer's reach line, does not see the owner's remote activity.
    ok_atm(
        &sb,
        &[
            "send",
            "builder",
            "--blocker",
            "run $ATM status --json ; say checked",
        ],
    );
    let ran = sb.logged("ran");
    let own: Value = serde_json::from_str(ran[0].split_once(" -> 0: ").unwrap().1).unwrap();
    assert!(
        !own["agents"].is_null() && own.get("peer_owed").is_none(),
        "{own}"
    );
}

#[test]
fn a_removed_peer_leaves_unseen_messages_without_an_unanswerable_blocker() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut params = incoming("coder", &owner, 1);
    params["blocker"] = json!(true);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let status = || sb.call("status", json!({})).unwrap();
    assert_eq!(
        status()["peer_owed"]["coder@south"]["blocked"],
        json!(["m1"])
    );

    drop(daemon);
    federate(&sb, "north", 0, &[]);
    let _daemon = start(&sb, &[]);
    assert_eq!(
        status()["peer_owed"],
        json!({"coder@south":{"unseen":1,"blocked":[]}})
    );
    assert_eq!(
        ok_atm(&sb, &["seen", "coder@south", "m1"]),
        "0 unseen from coder@south\n"
    );
    assert!(status().get("peer_owed").is_none());
}

#[test]
fn permanent_refusals_advance_the_mark_but_startup_conflicts_do_not() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    // A record filed since startup has no delivery thread yet.
    launch(&sb, "starting", &[]);
    let conflict = deliver(port, &incoming("coder", "starting", 20));
    assert_eq!(conflict["error"]["code"], "conflict");
    let delayed = incoming("coder", "absent", 9);
    let denied = deliver(port, &delayed);
    assert_eq!(denied["error"]["code"], "not_found");
    ok_atm(&sb, &["start", "absent"]);
    assert_eq!(deliver(port, &delayed), denied);
    assert_eq!(
        deliver(port, &incoming("coder", "builder", 8))["error"]["code"],
        "refused"
    );
    assert!(stored(&sb).is_empty());
    assert_eq!(
        deliver(port, &incoming("coder", "builder", 10))["result"]["taken"],
        "stored"
    );
    assert_eq!(deliver(port, &delayed), denied);
    drop(daemon);
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    assert_eq!(deliver(port, &delayed)["error"]["code"], "refused");
    assert_eq!(stored(&sb).len(), 1);
}

#[test]
fn reusing_a_stored_number_with_other_content_is_not_a_retry() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let mut params = incoming("coder", "builder", 1);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    params["sent_at"] = json!(u64::MAX);
    params["reply_to"] = json!({"install": "north", "store": SENDER_STORE, "number": 9});
    assert_eq!(deliver(port, &params)["result"]["taken"], "had");
    params["body"] = json!("different content");
    let refused = deliver(port, &params);
    assert_eq!(refused["error"]["code"], "refused");
    assert_eq!(
        refused["error"]["message"],
        "the message number already has different content"
    );
    assert_eq!(stored(&sb).len(), 1);
    let log = log_of(daemon);
    assert_eq!(
        log.lines()
            .filter(|line| line.contains("peer 'south' store has gone back"))
            .count(),
        1,
        "{log}"
    );
}

#[test]
fn a_new_store_can_start_at_one_and_a_reference_to_an_old_store_loses_its_link() {
    let north_port = ReservedPort::bind();
    let south_port = ReservedPort::bind();
    let port = north_port.port();
    let (receiver, sender) = (Sandbox::new(), Sandbox::new());
    federate(
        &receiver,
        "north",
        port,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH)],
    );
    federate(
        &sender,
        "south",
        south_port.port(),
        &[Peer::at("north", port, NORTH_SOUTH)],
    );
    launch(&receiver, "builder", &[]);
    launch(&sender, "worker", &[]);
    let receiver_daemon = start(&receiver, &[]);
    let sender_daemon = start(&sender, &[]);
    sender
        .call("send", json!({"to": "worker", "body": "before the reset"}))
        .unwrap();
    let old_sender = store_id(&sender);
    let mut params = incoming("coder", "builder", 7);
    params["store"] = json!(old_sender);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let old_receiver = store_id(&receiver);
    // Restart with nonempty logs: both store ids and the peer's mark persist.
    drop(sender_daemon);
    drop(receiver_daemon);
    drop(start(&sender, &[]));
    let receiver_daemon = start(&receiver, &[]);
    assert_eq!(store_id(&sender), old_sender);
    assert_eq!(store_id(&receiver), old_receiver);
    assert_eq!(deliver(port, &params)["result"]["taken"], "had");
    params["to"] = json!("now-absent");
    params["number"] = json!(6);
    assert_eq!(deliver(port, &params)["error"]["code"], "refused");
    assert_eq!(stored(&receiver).len(), 1);

    fs::remove_file(sender.paths.log()).unwrap();
    let _sender_daemon = start(&sender, &[]);
    assert_eq!(
        sender
            .call("send", json!({"to": "worker", "body": "new m1"}))
            .unwrap()["id"],
        "m1"
    );
    let new_sender = store_id(&sender);
    assert_ne!(new_sender, old_sender);
    params["to"] = json!("builder");
    params["store"] = json!(new_sender);
    params["number"] = json!(1);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    // A peer-origin reference resolves even if the message has a different local number.
    params["number"] = json!(2);
    params["reply_to"] = json!({"install": "south", "store": new_sender, "number": 1});
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    assert_eq!(stored(&receiver)[2].reply_to.unwrap().to_string(), "m2");

    drop(receiver_daemon);
    fs::remove_file(receiver.paths.log()).unwrap();
    let _receiver_daemon = start(&receiver, &[]);
    // A new m1 is between the same addresses. Its old store id is still not a valid anchor.
    params["number"] = json!(3);
    params["reply_to"] = Value::Null;
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let new_receiver = store_id(&receiver);
    assert_ne!(new_receiver, old_receiver);
    params["number"] = json!(4);
    params["reply_to"] = json!({"install": "north", "store": old_receiver, "number": 1});
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    assert!(stored(&receiver)[1].reply_to.is_none());
    params["number"] = json!(5);
    params["reply_to"]["store"] = json!(new_receiver);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    assert_eq!(stored(&receiver)[2].reply_to.unwrap().to_string(), "m1");
}

fn follow(sb: &Sandbox) -> client::Lines {
    client::open(&sb.paths.socket(), "history", json!({"follow": true}), WAIT).unwrap()
}

fn next_matching(history: &mut client::Lines, keep: impl Fn(&Message) -> bool) -> Message {
    loop {
        let row = history.next(Some(WAIT)).unwrap().unwrap();
        let message: Message = serde_json::from_value(row["message"].clone()).unwrap();
        if keep(&message) {
            return message;
        }
    }
}

fn next_final(history: &mut client::Lines, body: &str) -> Message {
    next_matching(history, |message| {
        message.final_text && message.body == body
    })
}

fn scripted_pair(north_reach: &str, south_reach: &str) -> Pair {
    let (north_port, south_port) = (ReservedPort::bind(), ReservedPort::bind());
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    federate(
        &north,
        "north",
        north_port.port(),
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach(north_reach)],
    );
    federate(
        &south,
        "south",
        south_port.port(),
        &[Peer::at("north", north_port.port(), NORTH_SOUTH).reach(south_reach)],
    );
    launch_scripted(&north, "coder", "claude");
    launch_scripted(&south, "reviewer", "claude");
    Pair {
        north: Node::new(north, vec![north_port]),
        south: Node::new(south, vec![south_port]),
    }
}

fn bounded_atm(sb: &Sandbox, args: &[&str]) -> std::process::Output {
    let exe = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm");
    Command::new("timeout")
        .arg(WAIT.as_secs().to_string())
        .arg(exe)
        .args(args)
        .env("ATM_CORE_HOME", &sb.paths.root)
        .env_remove("ATM_AGENT")
        .env("ATM_SOCKET", sb.paths.socket())
        .current_dir(sb.dir.path())
        .output()
        .unwrap()
}

fn ok_atm(sb: &Sandbox, args: &[&str]) -> String {
    let output = bounded_atm(sb, args);
    assert!(output.status.success(), "atm {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn messages_answers_and_explicit_replies_cross_in_both_directions() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    let mut about = follow(&north);
    let body = "run $ATM send --reply-to $ID 'explicit from south' ; say final from south";
    let printed = ok_atm(&north, &["send", "reviewer@south", "--blocker", body]);
    assert_eq!(
        printed,
        "m1 sent to reviewer@south\nreviewer@south: explicit from south\n"
    );
    let last = next_final(&mut about, "final from south");
    assert_eq!(last.reply_to.unwrap().to_string(), "m1");
    assert_eq!(last.from.to_string(), "reviewer@south");
    assert_eq!(stored(&north)[1].reply_to.unwrap().to_string(), "m1");
    assert_eq!(stored(&south)[1].reply_to.unwrap().to_string(), "m1");
    assert_eq!(stored(&south)[2].reply_to.unwrap().to_string(), "m1");
    let printed = ok_atm(
        &north,
        &[
            "send",
            "--reply-to",
            &last.id.to_string(),
            "--blocker",
            "say linked",
        ],
    );
    assert!(printed.ends_with("reviewer@south: linked\n"), "{printed}");
    assert_eq!(stored(&south)[3].reply_to.unwrap().to_string(), "m3");
    assert!(ok_atm(
        &south,
        &["send", "coder@north", "--blocker", "say final from north"]
    )
    .ends_with("coder@north: final from north\n"));
    let history = ok_atm(&north, &["history", "reviewer@south"]);
    assert!(
        history.contains("final from south") && !history.contains("final from north"),
        "{history}"
    );
}

#[test]
fn an_agent_can_send_a_first_message_to_the_owner_of_a_peer() {
    let Pair { north, south } = scripted_pair("\"all\"", "[]");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut history = follow(&south);
    let body = format!("run $ATM send {owner}@south 'first to the owner' ; say done");
    ok_atm(&north, &["send", "coder", "--blocker", &body]);
    let received = next_matching(&mut history, |m| m.body == "first to the owner");
    assert_eq!(received.from.to_string(), "coder@north");
    assert_eq!(received.to.to_string(), owner);
    assert!(received.reply_to.is_none());

    south
        .call(
            "person.add",
            json!({"name": "guest", "reach": ["reviewer"]}),
        )
        .unwrap();
    for recipient in ["@guest@south", "@not-a-person@south"] {
        let output = bounded_atm(&north, &["send", recipient, "--blocker", "not delivered"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout)
            .ends_with(&format!("{recipient} cannot be reached\n")));
    }
    assert_eq!(stored(&south).len(), 1);
}

#[test]
fn remote_content_does_not_gain_local_command_or_file_authority() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    launch_scripted(&south, "coder", "claude"); // A local agent with the remote sender's name.
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    assert!(
        ok_atm(&north, &["send", "reviewer@south", "--blocker", "/clear"])
            .ends_with("reviewer@south: echo: /clear\n")
    );
    let text = south.logged("text").join("\n");
    assert!(
        text.contains("@north, a person in another atm install and not your owner")
            && text.contains("\\n> /clear"),
        "{text}"
    );
    let file = south.dir.path().join("fixture.txt");
    fs::write(&file, "local file").unwrap();
    ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            &format!(
                "run $ATM send reviewer@south '[file] {}' ; say sent",
                file.display()
            ),
        ],
    );
    let mut history = follow(&south);
    let message = next_matching(&mut history, |m| m.from.to_string() == "coder@north");
    let file_error = south
        .call("history.file", json!({"id": message.id, "path": file}))
        .unwrap_err();
    assert!(
        file_error
            .to_string()
            .contains("only an agent message can name a file"),
        "{file_error}"
    );

    let before = stored(&north).len();
    for (params, why) in [
        (
            json!({"to": "reviewer@south", "as": "@ada@south", "body": "no"}),
            "bad address",
        ),
        (
            json!({"to": "reviewer@south", "body": "[Image #1]", "images": [{"number": 1, "path": file}]}),
            "pictures cannot be sent",
        ),
        (
            json!({"edits": "m1", "body": "changed"}),
            "another install cannot be edited",
        ),
    ] {
        let error = north.call("send", params).unwrap_err();
        assert!(error.to_string().contains(why), "{error}");
    }
    // Wait for the remote agent's final text before comparing the log count.
    let mut history = follow(&north);
    next_final(&mut history, &format!("echo: [file] {}", file.display()));
    assert!((before..=before + 1).contains(&stored(&north).len()));
    let scheduled = bounded_atm(
        &south,
        &[
            "schedule",
            "add",
            "reviewer",
            "--for",
            "coder@north",
            "--in",
            "1h",
            "later",
        ],
    );
    assert!(!scheduled.status.success());
    assert_eq!(
        String::from_utf8_lossy(&scheduled.stderr),
        "atm: a schedule is for a person or an agent in this install; coder@north is in another one\n"
    );
}

#[test]
fn the_ninth_agent_reply_is_refused_on_either_side() {
    for start_north in [true, false] {
        let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
        let script = r#"if ! "$ATM" send --reply-to "$ID" 'run sh reply.sh ; say processed' > result.txt 2>&1; then
    "$ATM" send "@$(id -un)" "thread refused: $(cat result.txt)"
fi"#;
        for sb in [&north, &south] {
            fs::write(sb.dir.path().join("reply.sh"), script).unwrap();
        }
        let _north = start(&north, &[]);
        let _south = start(&south, &[]);
        listening(&north);
        listening(&south);
        let (sb, local, remote) = if start_north {
            (&north, "coder", "reviewer@south")
        } else {
            (&south, "reviewer", "coder@north")
        };
        let mut thread = follow(sb);
        let body = format!("run $ATM send {remote} 'run sh reply.sh' ; say started");
        ok_atm(sb, &["send", local, "--blocker", &body]);
        let refusal = next_matching(&mut thread, |m| m.body.starts_with("thread refused:"));
        assert!(
            refusal.body.contains("8 agent messages in a row"),
            "{refusal:?}"
        );
        assert_eq!(refusal.from.to_string(), local);
        let typed = stored(&north)
            .into_iter()
            .chain(stored(&south))
            .filter(|m| m.origin.is_some() && m.wants_answer())
            .count();
        assert_eq!(typed, 8);
    }
}

#[test]
fn stop_notices_cross_one_at_a_time_without_local_numbers() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    let mut here = follow(&north);
    let mut there = follow(&south);
    ok_atm(&north, &["send", "reviewer@south", "gate held ; say never"]);
    ok_atm(&north, &["send", "reviewer@south", "say never either"]);
    ok_atm(
        &north,
        &["send", "reviewer@south", "--fyi", "FYI before stop"],
    );
    next_matching(&mut there, |m| m.fyi);
    ok_atm(&south, &["stop", "reviewer"]);
    let mut replies = Vec::new();
    for _ in 0..3 {
        let notice = next_matching(&mut here, |m| m.notice);
        assert_eq!(notice.from.to_string(), "reviewer@south");
        assert!(notice.also_answers.is_empty());
        replies.push((notice.reply_to.unwrap().number(), notice.body));
    }
    replies.sort_unstable();
    assert_eq!(
        replies,
        [
            (1, "reviewer stopped before answering".into()),
            (2, "reviewer stopped before answering".into()),
            (3, "reviewer stopped: FYI was not delivered".into()),
        ]
    );
}

#[test]
fn a_refused_final_text_does_not_get_a_notice() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    fs::write(
        north.dir.path().join("kick.sh"),
        r#""$ATM" send reviewer@south 'gate held ; say refused final'"#,
    )
    .unwrap();
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    let mut history = follow(&south);
    ok_atm(
        &north,
        &["send", "coder", "--blocker", "run sh kick.sh ; say sent"],
    );
    next_matching(&mut history, |m| m.origin.is_some());
    ok_atm(&north, &["stop", "coder"]);
    fs::write(south.dir.path().join("held.release"), "").unwrap();
    let sent = next_final(&mut history, "refused final");
    assert_eq!(sent.to.to_string(), "coder@north");
    let refused = bounded_atm(
        &south,
        &["send", "coder@north", "--blocker", "no one there"],
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stdout).contains("no agent 'coder@north' is running"));
    assert!(!stored(&south).iter().any(|m| m.reply_to == Some(sent.id)));
}

#[test]
fn peer_reach_denials_do_not_leak_agents_or_peers() {
    let Pair { north, south } = scripted_pair("[]", "[]");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&south);
    let attempt = || {
        let answer = bounded_atm(
            &north,
            &["send", "reviewer@south", "--blocker", "say never"],
        );
        assert!(!answer.status.success(), "{answer:?}");
        let printed = String::from_utf8(answer.stdout).unwrap();
        assert!(
            printed.ends_with("no agent 'reviewer@south' is running\n"),
            "{printed}"
        );
        stored(&north).last().unwrap().body.clone()
    };
    let hidden = attempt();
    ok_atm(&south, &["stop", "reviewer"]);
    assert_eq!(attempt(), hidden);
    assert!(stored(&south).is_empty());
    let denied = ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            "run $ATM send reviewer@south say never 2>&1 ; say done",
        ],
    );
    assert!(denied.ends_with("coder: done\n"), "{denied}");
    assert!(north.logged("ran")[0].ends_with("no agent 'reviewer@south' is running"));
    let earlier = stored(&north).len();
    let unknown = bounded_atm(&north, &["send", "reviewer@absent", "say never"]);
    assert!(!unknown.status.success());
    assert_eq!(stored(&north).len(), earlier);
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no agent 'reviewer@absent' is running")
    );
    let plain = Sandbox::new();
    let _plain = start(&plain, &[]);
    let off = bounded_atm(&plain, &["send", "reviewer@absent", "say never"]);
    assert_eq!(unknown.stderr, off.stderr);
    assert!(stored(&plain).is_empty());
}

fn wait_held(daemon: &Atmd, sb: &Sandbox, peer: &str, kind: &str) -> Value {
    daemon.line(&format!("atmd: peer '{peer}' delivery held: {kind} ("));
    let state = peer_state(sb, peer);
    assert_eq!(state["queue"]["held"]["kind"], kind, "{state}");
    state
}

fn south_lists_north(sb: &Sandbox) {
    let addr = peer_list(sb)["door"]["address"]
        .as_str()
        .unwrap()
        .parse::<std::net::SocketAddr>()
        .unwrap();
    assert!(ask(addr.port(), "south", "north", NORTH_SOUTH, LIST).unwrap()["result"].is_object());
}

#[test]
fn a_down_peer_queues_in_order_and_a_waiting_send_is_refused() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let north_daemon = start(&north, &[]);
    ok_atm(&north, &["send", "reviewer@south", "say first"]);
    wait_held(&north_daemon, &north, "south", "unreachable");
    for (id, word) in [(2, "second"), (3, "third")] {
        let queued = ok_atm(&north, &["send", "reviewer@south", &format!("say {word}")]);
        assert!(
            queued.starts_with(&format!(
                "m{id} queued for reviewer@south: south is unreachable since "
            )),
            "{queued}"
        );
    }
    wait_state(&north, "south", "unreachable");
    let list = atm_list(&north, &[]).join("\n");
    assert!(
        list.contains("south: unreachable since ") && list.contains(", 3 messages waiting"),
        "{list}"
    );
    let denied = bounded_atm(
        &north,
        &["send", "reviewer@south", "--blocker", "say never"],
    );
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("send without --blocker to queue it"));
    assert_eq!(stored(&north).len(), 3);
    let owner = peer_state(&north, "south");
    assert_eq!(owner["queue"]["waiting"], 3, "{owner}");
    assert_eq!(owner["queue"]["held"]["kind"], "unreachable", "{owner}");
    fs::write(north.dir.path().join("request.py"), RAW_REQUEST).unwrap();
    ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            "run python3 request.py peer.list ; run $ATM list | grep '^south:' ; say checked",
        ],
    );
    let ran = north.logged("ran");
    let reply: Value = serde_json::from_str(ran[0].split_once(" -> 0: ").unwrap().1).unwrap();
    let row = &reply["result"]["peers"][0];
    assert_eq!(row["name"], "south", "{reply}");
    assert_eq!(row["state"], "unreachable", "{reply}");
    assert!(row.get("queue").is_none(), "{row}");
    let cli_row = ran[1].split_once(" -> 0: ").unwrap().1;
    assert!(
        cli_row.starts_with("south: unreachable since "),
        "{cli_row}"
    );
    assert!(!cli_row.contains("waiting"), "{cli_row}");

    let _south = start(&south, &[]);
    listening(&south);
    let mut history = follow(&south);
    south_lists_north(&north);
    next_final(&mut history, "third");
    let attempts: Vec<_> = stored(&south)
        .into_iter()
        .filter_map(|m| m.origin.map(|o| (o.number().get(), m.body)))
        .collect();
    assert_eq!(
        attempts,
        [
            (1, "say first".into()),
            (2, "say second".into()),
            (3, "say third".into())
        ]
    );
}

#[test]
fn a_local_switch_drains_the_queue_without_dialling_and_survives_restart() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let (north_port, south_port) = (north.port(), south.port());
    let daemon = start(&north, &[]);
    ok_atm(&north, &["send", "reviewer@south", "say first"]);
    wait_held(&daemon, &north, "south", "unreachable");
    ok_atm(&north, &["send", "reviewer@south", "say second"]);
    let mut history = follow(&north);
    let mut remote = incoming("reviewer", "coder", 1);
    remote["body"] = json!("say queued final");
    assert_eq!(deliver(north_port, &remote)["result"]["taken"], "stored");
    let final_text = next_final(&mut history, "queued final");
    assert_eq!(final_text.to.to_string(), "reviewer@south");
    wait_state(&north, "south", "unreachable");
    let uncalled = TcpListener::bind((Ipv4Addr::LOCALHOST, south_port)).unwrap();
    uncalled.set_nonblocking(true).unwrap();

    for _ in 0..2 {
        assert_eq!(
            ok_atm(&north, &["peer", "off", "south"]),
            "south is off: nothing more crosses until `atm peer on south`; already committed traffic cannot be recalled\n"
        );
    }
    let name = "south".parse().unwrap();
    let marker = north.paths.peer_off(&name);
    assert_eq!(
        fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cursor = north.paths.peer_cursor(&name);
    let drained = || {
        fs::read(&cursor)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|cut| cut["number"] == final_text.number())
    };
    wait_file_until(&cursor, drained);
    wait_peer(&north, "south", |peer| peer.get("queue").is_none());
    assert_eq!(
        peer_rows(&north, 1),
        ["south: off (it was switched off by the owner)"]
    );
    let no_calls = || {
        assert_eq!(
            uncalled.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        )
    };
    no_calls();
    let messages = stored(&north);
    let failures: Vec<_> = messages
        .iter()
        .filter(|m| m.notice)
        .map(|m| (m.reply_to.unwrap().number(), m.body.as_str()))
        .collect();
    assert_eq!(
        failures,
        [(1, "south is switched off"), (2, "south is switched off")]
    );

    let assert_off = || {
        let denied = bounded_atm(&north, &["send", "reviewer@south", "never sent"]);
        assert!(!denied.status.success(), "{denied:?}");
        assert_eq!(
            String::from_utf8_lossy(&denied.stderr).trim(),
            "atm: south is off: it was switched off by the owner"
        );
        let off = json!({"error": {"code": "off", "message": "this link is switched off"}});
        for request in [
            LIST,
            r#"{"method":"deliver","params":false}"#,
            r#"{"method":"unknown","params":{}}"#,
        ] {
            assert_eq!(
                ask(north_port, "south", "north", NORTH_SOUTH, request).unwrap(),
                off
            );
        }
        assert_eq!(stored(&north).len(), messages.len());
    };
    assert_off();
    drop(daemon);
    // Reopen with a lost checkpoint so the booted shipper has an unsettled final to look at.
    fs::remove_file(&cursor).unwrap();
    let _north = start(&north, REFRESH);
    assert_off();
    assert_eq!(peer_state(&north, "south")["state"], "off");
    wait_file_until(&cursor, drained);
    no_calls();
    drop(uncalled);

    let _south = start(&south, &[]);
    listening(&south);
    for _ in 0..2 {
        assert_eq!(ok_atm(&north, &["peer", "on", "south"]), "south is on\n");
    }
    assert!(!marker.exists());
    wait_state(&north, "south", "answered");
    let mut history = follow(&south);
    ok_atm(&north, &["send", "reviewer@south", "say after on"]);
    next_final(&mut history, "after on");
    let crossed: Vec<_> = stored(&south)
        .into_iter()
        .filter(|m| m.origin.is_some())
        .map(|m| m.body)
        .collect();
    assert_eq!(crossed, ["say after on"]);
}

#[test]
fn a_new_session_gets_the_paired_install_intro_while_its_link_is_off() {
    let Pair {
        north,
        south: _south,
    } = scripted_pair("['coder']", "\"all\"");
    let _north = start(&north, &[]);
    ok_atm(&north, &["peer", "off", "south"]);
    launch_scripted(&north, "coder", "claude");
    ok_atm(&north, &["send", "coder", "--blocker", "say local"]);
    let text = north.logged("text").join("\n");
    assert!(
        text.contains("A name written NAME@INSTALL is an agent or a person in another atm install"),
        "{text}"
    );
}

#[test]
fn switching_off_ends_waiting_sends_here_and_on_the_peers_next_delivery() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let north_port = north.port();
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let waiting = |sb: &Sandbox, to: String, body: &str| {
        let mut reply = client::open(
            &sb.paths.socket(),
            "send",
            json!({"to": to, "body": body, "blocker": true, "wait": true}),
            WAIT,
        )
        .unwrap();
        assert_eq!(reply.next(Some(WAIT)).unwrap().unwrap()["waiting"], true);
        reply
    };
    let mut north_log = follow(&north);
    let mut south_log = follow(&south);
    let mut here = waiting(&north, format!("{owner}@south"), "north waits");
    assert!(next_matching(&mut south_log, |m| m.body == "north waits")
        .origin
        .is_some());
    let mut there = waiting(&south, format!("{owner}@north"), "south waits");
    assert!(next_matching(&mut north_log, |m| m.body == "south waits")
        .origin
        .is_some());

    let mut blocker = incoming("reviewer", &owner, 1);
    blocker["store"] = json!("0123456789abcdef0123456789abcdef");
    blocker["blocker"] = json!(true);
    assert_eq!(deliver(north_port, &blocker)["result"]["taken"], "stored");
    let blocked = || {
        north.call("status", json!({})).unwrap()["peer_owed"]["reviewer@south"]["blocked"].clone()
    };
    let before = blocked();
    assert_eq!(before.as_array().unwrap().len(), 1);
    assert!(!stored(&south).iter().any(|m| m.notice));
    ok_atm(&north, &["peer", "off", "south"]);
    assert_eq!(blocked(), json!([]));
    assert_eq!(
        here.next(Some(WAIT)).unwrap().unwrap()["reply"]["body"],
        "south was switched off; delivery is uncertain"
    );
    let sent = ok_atm(&south, &["send", "coder@north", "off at the door"]);
    assert!(sent.starts_with('m'), "{sent}");
    assert_eq!(
        there.next(Some(WAIT)).unwrap().unwrap()["reply"]["body"],
        "north has switched this link off"
    );
    let notice = next_matching(&mut south_log, |m| {
        m.notice && m.from.to_string() == "coder@north"
    });
    assert_eq!(
        notice.body,
        "north has switched this link off; not delivered"
    );
    assert!(!stored(&north).iter().any(|m| m.body == "off at the door"));
    ok_atm(&north, &["peer", "on", "south"]);
    assert_eq!(blocked(), before);
}

#[test]
fn a_background_ask_ends_an_owners_wait_when_the_peer_switches_off() {
    let Pair { north, south } = pair("[]", "[]", NORTH_SOUTH);
    let hidden = Asker::start(&north, "reviewer");
    let _north = start(&north, REFRESH);
    let _south = start(&south, &[]);
    let mut south_log = follow(&south);
    let owner = format!("@{}@south", atmd::procid::own_login().unwrap());
    let mut waiting = client::open(
        &north.paths.socket(),
        "send",
        json!({"to": owner, "body": "north waits", "blocker": true, "wait": true}),
        WAIT,
    )
    .unwrap();
    assert_eq!(waiting.next(Some(WAIT)).unwrap().unwrap()["waiting"], true);
    assert!(next_matching(&mut south_log, |m| m.body == "north waits")
        .origin
        .is_some());
    ok_atm(&south, &["peer", "off", "north"]);
    // No list on north and no further send: only the asker can learn that south switched off.
    assert_eq!(
        waiting.next(Some(WAIT)).unwrap().unwrap()["reply"]["body"],
        "south has switched this link off"
    );
    wait_state(&north, "south", "refused");
    assert_eq!(
        peer_rows(&north, 1),
        ["south: refused (it has switched this link off)"]
    );
    hidden.assert_no_peer();
}

#[test]
fn off_finishes_a_call_already_under_way_and_immediate_on_keeps_the_cancelled_queue() {
    use std::sync::mpsc;
    let north = Sandbox::new();
    let north_reserved = ReservedPort::bind();
    let north_port = north_reserved.port();
    let (hitting, hit) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let south_port = answering_with(NORTH_SOUTH, move |request| {
        if request["method"] == "list" {
            return json!({"result":{"agents":[]}});
        }
        let body = request["params"]["body"].as_str().unwrap();
        if body == "in flight" {
            // The peer calls back while our outgoing call is still active. Both directions must progress.
            assert!(
                ask(north_port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"].is_object()
            );
            hitting.send(body.to_owned()).unwrap();
            finish.recv_timeout(WAIT).unwrap();
            let reply = ask(north_port, "south", "north", NORTH_SOUTH, LIST).unwrap();
            assert_eq!(reply["error"]["code"], "off");
        } else {
            hitting.send(body.to_owned()).unwrap();
        }
        json!({"result":{"taken":"stored"}})
    });
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    let _north = start(&north, &[("ATM_CORE_PEER_EXCHANGE_MS", "30000")]);
    ok_atm(&north, &["send", "reviewer@south", "in flight"]);
    assert_eq!(hit.recv_timeout(WAIT).unwrap(), "in flight");
    ok_atm(&north, &["send", "reviewer@south", "behind the cut"]);
    let marker = north.paths.peer_off(&"south".parse().unwrap());
    thread::scope(|scope| {
        let (returned, off) = mpsc::channel();
        let sandbox = &north;
        scope.spawn(move || {
            returned
                .send(sandbox.call("peer.off", json!({"name":"south"})).unwrap())
                .unwrap();
        });
        wait_file(&marker);
        let new_send = bounded_atm(&north, &["send", "reviewer@south", "not admitted"]);
        assert!(!new_send.status.success());
        assert!(matches!(off.try_recv(), Err(mpsc::TryRecvError::Empty)));
        release.send(()).unwrap();
        assert_eq!(off.recv_timeout(WAIT).unwrap()["off"], true);
    });

    // Ask immediately; no test observation of the queue or cursor is interposed.
    ok_atm(&north, &["peer", "on", "south"]);
    let messages = stored(&north);
    let notices: Vec<_> = messages.iter().filter(|m| m.notice).collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].reply_to.unwrap().number(), 2);
    assert_eq!(notices[0].body, "south is switched off");
    ok_atm(&north, &["send", "reviewer@south", "after on"]);
    assert_eq!(hit.recv_timeout(WAIT).unwrap(), "after on");
}

#[test]
fn a_delayed_sealed_off_does_not_end_a_send_admitted_after_that_call_started() {
    use std::sync::mpsc;
    let north = Sandbox::new();
    let (calls, arrived) = mpsc::channel();
    let (admitted, wait_started) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    let first = std::cell::Cell::new(true);
    let delivered = std::cell::Cell::new(false);
    let refused = std::cell::Cell::new(false);
    let south_port = answering_with(NORTH_SOUTH, move |request| {
        match request["method"].as_str().unwrap() {
            "list" if first.replace(false) => {
                // The first ask started at boot. Finish it only after the old wait exists, so
                // the next ask starts with that wait inside its cut.
                wait_started.recv_timeout(WAIT).unwrap();
                json!({"result":{"agents":[]}})
            }
            "list" if delivered.get() && !refused.replace(true) => {
                calls.send("list").unwrap();
                finish.recv_timeout(WAIT).unwrap();
                json!({"error":{"code":"off", "message":"this link is switched off"}})
            }
            "list" => json!({"result":{"agents":[]}}),
            "deliver" => {
                delivered.set(true);
                calls.send("deliver").unwrap();
                json!({"result":{"taken":"stored"}})
            }
            method => panic!("unexpected peer method: {method}"),
        }
    });
    federate(
        &north,
        "north",
        0,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    let north_daemon = start(&north, REFRESH);
    let north_port = north_daemon.listening_port();
    let wait = |body| {
        client::open(
            &north.paths.socket(),
            "send",
            json!({"to":"reviewer@south", "body":body, "blocker":true, "wait":true}),
            WAIT,
        )
        .unwrap()
    };
    let mut prior = wait("old wait");
    assert_eq!(prior.next(Some(WAIT)).unwrap().unwrap()["id"], "m1");
    admitted.send(()).unwrap();
    assert_eq!(arrived.recv_timeout(WAIT).unwrap(), "deliver");
    assert_eq!(arrived.recv_timeout(WAIT).unwrap(), "list");
    let mut newer = wait("new wait");
    let sent = newer.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(sent["id"], "m2");
    release.send(()).unwrap();
    assert_eq!(
        prior.next(Some(WAIT)).unwrap().unwrap()["reply"]["body"],
        "south has switched this link off"
    );
    assert_eq!(arrived.recv_timeout(WAIT).unwrap(), "deliver");
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut final_text = incoming("reviewer", &owner, 1);
    final_text["final_text"] = json!(true);
    final_text["body"] = json!("new answer");
    final_text["reply_to"] = json!({"install":"north", "store":store_id(&north), "number":2});
    assert_eq!(
        deliver(north_port, &final_text)["result"]["taken"],
        "stored"
    );
    assert_eq!(
        newer.next(Some(WAIT)).unwrap().unwrap()["reply"]["body"],
        "new answer"
    );
}

#[test]
fn an_owner_status_follow_recounts_blockers_without_an_append_at_either_switch() {
    let north = north();
    let daemon = start(&north, &[]);
    let port = daemon.listening_port();
    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    let mut params = incoming("reviewer", &owner, 1);
    params["blocker"] = json!(true);
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let mut follow = client::open(
        &north.paths.socket(),
        "status",
        json!({"follow":true}),
        WAIT,
    )
    .unwrap();
    let mut owed = || {
        follow.next(Some(WAIT)).unwrap().unwrap()["peer_owed"]["reviewer@south"]["blocked"].clone()
    };
    assert_eq!(owed(), json!(["m1"]));
    ok_atm(&north, &["peer", "off", "south"]);
    assert_eq!(owed(), json!([]));
    ok_atm(&north, &["peer", "on", "south"]);
    assert_eq!(owed(), json!(["m1"]));
    assert_eq!(stored(&north).len(), 1);
}

#[test]
fn an_unusable_off_marker_leaves_the_link_off_and_reports_uncertain_durability() {
    let north = north();
    let daemon = start(&north, &[]);
    let port = daemon.listening_port();
    let marker = north.paths.peer_off(&"south".parse().unwrap());
    fs::create_dir(&marker).unwrap();
    for action in ["off", "on"] {
        let shown = ok_atm(&north, &["peer", action, "south"]);
        assert!(
            shown.starts_with("south is off:")
                && shown.contains("durability across restart is uncertain"),
            "{shown}"
        );
        assert_eq!(
            ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["error"]["code"],
            "off"
        );
    }
    fs::remove_dir(&marker).unwrap();
    assert_eq!(ok_atm(&north, &["peer", "on", "south"]), "south is on\n");
    assert!(ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"].is_object());
}

#[test]
fn a_peer_switch_is_owner_only_even_when_the_peer_has_no_key() {
    let sb = Sandbox::scripted();
    let south_port = ReservedPort::bind();
    let mut south = Peer::at("south", south_port.port(), NORTH_SOUTH);
    south.key = None;
    federate(&sb, "north", 0, &[south]);
    launch_scripted(&sb, "coder", "claude");
    let _north = start(&sb, &[]);
    ok_atm(&sb, &["person", "add", "lee", "--reach", "coder"]);
    let dir = sb.dir.path();
    let raw = dir.join("request.py");
    fs::write(&raw, RAW_REQUEST).unwrap();
    let script = dir.join("try.sh");
    fs::write(
        &script,
        r#"set -e
for method in peer.off peer.on; do
    for name in south absent; do
        python3 "$1" "$method" "{\"name\":\"$name\"}"
    done
done > "$2.tmp"
mv "$2.tmp" "$2"
"#,
    )
    .unwrap();
    ok_atm(
        &sb,
        &[
            "send",
            "coder",
            "--blocker",
            "run sh try.sh request.py agent.json ; say checked",
        ],
    );
    let channel = dir.join("channel.json");
    fs::write(
        sb.paths.root.join("channels.toml"),
        format!(
            "[[channel]]\nname = 'desk'\ncommand = '/bin/sh'\nargs = {}\npeople = ['lee']\n",
            json!([script, raw, channel]),
        ),
    )
    .unwrap();
    sb.call("channel.start", json!({"name":"desk"})).unwrap();
    wait_file(&channel);
    for path in [dir.join("agent.json"), channel] {
        let result = fs::read_to_string(path).unwrap();
        let replies: Vec<Value> = result
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 4, "{result}");
        for reply in replies {
            assert_eq!(
                reply["error"],
                json!({"code":"refused","message":"only the owner can switch a peer off or on"})
            );
        }
    }
    sb.call("channel.stop", json!({"name":"desk"})).unwrap();
    for method in ["peer.off", "peer.on"] {
        let Err(client::CallError::Daemon(error)) = sb.call(method, json!({"name":"absent"}))
        else {
            panic!("the owner tried to switch a peer that was not configured");
        };
        assert_eq!(error.code, "not_found");
    }
    let reason = || peer_state(&sb, "south")["reason"].clone();
    assert_eq!(reason(), "its key file is missing");
    ok_atm(&sb, &["peer", "off", "south"]);
    assert_eq!(reason(), "it was switched off by the owner");
    ok_atm(&sb, &["peer", "on", "south"]);
    assert_eq!(reason(), "its key file is missing");
}

const FENCE: &str = "this turn was started by a message from another atm install (`south`), so atm refuses managing commands in it; if your own owner or lead wants this done, they can ask you in a message of their own";

/// Run the real CLI with the agent as its caller; preserve every command's output for assertions.
fn write_probes(sb: &Sandbox, commands: Value) {
    fs::write(sb.dir.path().join("commands.json"), commands.to_string()).unwrap();
    fs::write(
        sb.dir.path().join("probe.py"),
        r#"import json, os, subprocess, sys
results = {}
for name, args in json.load(open("commands.json")):
    done = subprocess.run([os.environ["ATM"], *args], capture_output=True, text=True)
    results[name] = [done.returncode, done.stdout, done.stderr]
with open(sys.argv[1], "w") as out:
    json.dump(results, out)
"#,
    )
    .unwrap();
}

fn probe_results(sb: &Sandbox, name: &str) -> Value {
    serde_json::from_slice(&fs::read(sb.dir.path().join(name)).unwrap()).unwrap()
}

#[test]
fn a_remote_turn_loses_manage_rights_and_the_same_seats_local_turn_keeps_them() {
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    let (sent_east, arriving_east) = std::sync::mpsc::channel();
    let east_port = answering_as("east", NORTH_EAST, move |request| {
        match request["method"].as_str() {
            Some("list") => json!({"result":{"agents":[]}}),
            Some("deliver") => {
                sent_east.send(request["params"].clone()).unwrap();
                json!({"result":{"taken":"stored"}})
            }
            _ => panic!("unexpected peer call: {request}"),
        }
    });
    federate(
        &north,
        "north",
        north_port,
        &[
            Peer::at("south", south_port, NORTH_SOUTH).reach("['chief', 'rookie']"),
            Peer::at("east", east_port, NORTH_EAST).reach("['chief', 'rookie']"),
        ],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH)],
    );
    let daemon = start(&north, &[]);
    let _south = start(&south, &[]);
    for (seat, lead, manage, launch) in [
        ("chief", None, true, true),
        ("rookie", None, false, true),
        ("worker", Some("chief"), false, true),
        ("spare", Some("chief"), false, false),
        ("stopper", Some("chief"), false, true),
    ] {
        north
            .call(
                "seat.new",
                json!({"name": seat, "dir": north.dir.path(), "lead": lead,
            "harness":"claude", "manage": manage}),
            )
            .unwrap();
        if launch {
            ok_atm(&north, &["start", "--seat", seat]);
        }
    }
    ok_atm(&north, &["start", "reader", "--harness", "claude"]);
    assert_eq!(
        deliver(north_port, &incoming("reviewer", "reader", 1))["error"]["code"],
        "not_found"
    );
    ok_atm(&north, &["send", "reader", "--blocker", "say trace ready"]);
    ok_atm(
        &north,
        &["schedule", "add", "worker", "--in", "1h", "say later"],
    );
    ok_atm(
        &north,
        &["send", "worker", "gate worker-busy ; say worker done"],
    );
    wait_file(&north.dir.path().join("worker-busy.entered"));

    let owner = format!("@{}", atmd::procid::own_login().unwrap());
    write_probes(
        &north,
        json!([
            ["start", ["start", "--seat", "spare"]],
            ["stop", ["stop", "stopper"]],
            ["interrupt", ["interrupt", "worker"]],
            ["restart", ["restart", "worker"]],
            [
                "seat",
                ["seat", "new", "planned", "--summary", "child seat"]
            ],
            ["trace", ["trace", "reader"]],
            ["own-trace", ["trace", "chief"]],
            ["status", ["status", "--json"]],
            [
                "add-own",
                ["schedule", "add", "--in", "1h", "--for", owner, "say later"]
            ],
            [
                "add-child",
                [
                    "schedule",
                    "add",
                    "worker",
                    "--in",
                    "1h",
                    "--for",
                    owner,
                    "say later"
                ]
            ],
            ["pause-child", ["schedule", "pause", "worker"]],
            ["resume-child", ["schedule", "resume", "worker"]],
            ["list-child", ["schedule", "list", "worker"]],
            ["rm-child", ["schedule", "rm", "s1"]],
            ["list-own", ["schedule", "list", "chief"]],
            ["list-all", ["schedule", "list"]],
            ["third-peer", ["send", "helper@east", "say third install"]],
            ["local", ["send", "reader", "say local"]],
            ["list", ["list"]],
            ["me", ["me"]],
            ["history", ["history"]],
            ["quiet", ["quiet", "0s"]]
        ]),
    );
    let record = |id| {
        Registry::new(north.paths.clone())
            .get(&agent_id(id))
            .unwrap()
            .unwrap()
    };
    let chief = record("chief").launcher;
    let worker = record("worker").launcher;
    let mut here = follow(&north);
    let mut there = follow(&south);
    ok_atm(&south, &["send", "chief@north",
        "run python3 probe.py remote.json ; run $ATM send --reply-to $ID 'explicit across the pair' ; say remote done",
    ]);
    next_final(&mut there, "remote done");
    assert!(stored(&south)
        .iter()
        .any(|m| m.origin.is_some() && m.body == "explicit across the pair"));
    let remote = probe_results(&north, "remote.json");
    for name in [
        "start",
        "stop",
        "interrupt",
        "restart",
        "seat",
        "trace",
        "add-own",
        "add-child",
        "pause-child",
        "resume-child",
        "list-child",
        "list-all",
        "rm-child",
        "third-peer",
    ] {
        assert_eq!(
            remote[name],
            json!([1, "", format!("atm: {FENCE}\n")]),
            "{name}"
        );
    }
    for name in [
        "own-trace",
        "status",
        "list-own",
        "local",
        "list",
        "me",
        "history",
        "quiet",
    ] {
        assert_eq!(remote[name][0], 0, "{name}: {}", remote[name]);
    }
    let reader_status = |rows: &Value| {
        let status: Value = serde_json::from_str(rows["status"][1].as_str().unwrap()).unwrap();
        status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "reader")
            .unwrap_or_else(|| panic!("reader not in {status}"))
            .clone()
    };
    assert!(reader_status(&remote)["dir"].is_null());
    assert!(arriving_east.try_recv().is_err());
    assert_eq!(record("worker").launcher, worker);
    assert!(!north.paths.record(&agent_id("spare")).exists());

    ok_atm(
        &north,
        &[
            "send",
            "chief",
            "--blocker",
            "run python3 probe.py local.json ; say local done",
        ],
    );
    let local = probe_results(&north, "local.json");
    for name in [
        "start",
        "stop",
        "interrupt",
        "restart",
        "seat",
        "trace",
        "own-trace",
        "status",
        "add-own",
        "pause-child",
        "resume-child",
        "list-child",
        "rm-child",
        "list-own",
        "third-peer",
        "local",
        "list",
        "me",
        "history",
        "quiet",
    ] {
        assert_eq!(local[name][0], 0, "{name}: {}", local[name]);
    }
    assert!(local["add-child"][2]
        .as_str()
        .unwrap()
        .contains("a seat adds schedules only for itself"));
    assert_eq!(reader_status(&local)["dir"], json!(north.dir.path()));
    assert_eq!(
        record("chief").launcher,
        chief,
        "a new local turn, not a fresh run, lifts the fence"
    );
    assert_eq!(
        arriving_east.recv_timeout(WAIT).unwrap()["body"],
        "say third install"
    );
    daemon.line("atmd: restarted worker");
    assert_ne!(record("worker").launcher, worker);

    ok_atm(
        &south,
        &[
            "send",
            "chief@north",
            "run $ATM restart 2>&1 ; say tried to restart myself",
        ],
    );
    next_final(&mut there, "tried to restart myself");
    assert_eq!(record("chief").launcher, chief);
    assert!(north
        .logged("ran")
        .iter()
        .any(|line| line == &format!("$ATM restart 2>&1 -> 1: atm: {FENCE}")));
    ok_atm(
        &north,
        &[
            "send",
            "chief",
            "--blocker",
            "run $ATM restart ; say local restart",
        ],
    );
    daemon.line("atmd: restarted chief");
    assert_ne!(record("chief").launcher, chief);

    write_probes(
        &north,
        json!([
            [
                "add-own",
                ["schedule", "add", "--in", "1h", "--for", owner, "say later"]
            ],
            [
                "third-peer",
                ["send", "helper@east", "say third install from rookie"]
            ],
            [
                "manage",
                ["seat", "new", "not-a-manager", "--summary", "no"]
            ]
        ]),
    );
    ok_atm(
        &north,
        &[
            "send",
            "rookie",
            "--blocker",
            "run python3 probe.py rookie-local.json ; say local rookie",
        ],
    );
    let rookie_local = probe_results(&north, "rookie-local.json");
    assert_eq!(rookie_local["add-own"][0], 0);
    assert_eq!(
        arriving_east.recv_timeout(WAIT).unwrap()["body"],
        "say third install from rookie"
    );
    ok_atm(
        &south,
        &[
            "send",
            "rookie@north",
            "run python3 probe.py rookie-remote.json ; say remote rookie",
        ],
    );
    next_final(&mut there, "remote rookie");
    let rookie_remote = probe_results(&north, "rookie-remote.json");
    assert_eq!(rookie_remote["manage"], rookie_local["manage"]);
    for name in ["add-own", "third-peer"] {
        assert_eq!(
            rookie_remote[name],
            json!([1, "", format!("atm: {FENCE}\n")]),
            "{name}"
        );
    }
    assert!(arriving_east.try_recv().is_err());
    assert!(next_matching(&mut here, |m| m.body
        == "run python3 probe.py rookie-remote.json ; say remote rookie")
    .origin
    .is_some());
}

fn start_managing_seat(sb: &Sandbox, name: &str) {
    sb.call(
        "seat.new",
        json!({"name": name, "dir": sb.dir.path(), "manage": true}),
    )
    .unwrap();
    ok_atm(sb, &["start", "--seat", name]);
}

#[test]
fn remote_blockers_and_fyis_wait_for_a_remote_turn_but_a_local_slip_keeps_its_fence() {
    let Pair { north, south } = scripted_pair("['chief']", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    start_managing_seat(&north, "chief");
    let dir = north.dir.path();
    let mut history = follow(&north);
    ok_atm(
        &north,
        &["send", "chief", "gate owner-turn ; say owner turn done"],
    );
    wait_file(&dir.join("owner-turn.entered"));

    ok_atm(
        &south,
        &["send", "chief@north", "--fyi", "remote fyi waits"],
    );
    south.call("send", json!({"to":"chief@north","blocker":true,"body":"gate remote-turn ; say remote turn done"})).unwrap();
    next_matching(&mut history, |m| m.fyi && m.body == "remote fyi waits");
    next_matching(&mut history, |m| m.origin.is_some() && m.blocker);
    let busy_inputs = || {
        north
            .logged("in")
            .iter()
            .filter(|s| *s == "user busy")
            .count()
    };
    let before = busy_inputs();
    north
        .call(
            "send",
            json!({"to":"chief","blocker":true,"body":"say local slip into owner turn"}),
        )
        .unwrap();
    wait_file_until(&north.log, || busy_inputs() > before);
    fs::write(dir.join("owner-turn.release"), "").unwrap();
    wait_file(&dir.join("remote-turn.entered"));

    let before = busy_inputs();
    north
        .call(
            "send",
            json!({"to":"chief","blocker":true,
        "body":"run $ATM start denied 2>&1 ; say local slip into remote turn"}),
        )
        .unwrap();
    wait_file_until(&north.log, || busy_inputs() > before);
    fs::write(dir.join("remote-turn.release"), "").unwrap();
    next_matching(&mut history, |m| {
        m.final_text && m.body.contains("remote turn done")
    });
    let ran = north.logged("ran");
    assert!(ran.iter().any(|line| line.ends_with(FENCE)), "{ran:?}");
    assert!(!north.paths.record(&agent_id("denied")).exists());
    let frames = north.logged("text");
    let frame = |script: &str| frames.iter().find(|text| text.contains(script)).unwrap();
    assert!(!frame("gate owner-turn").contains("remote fyi waits"));
    let remote = frame("gate remote-turn");
    assert!(
        remote.contains("remote fyi waits") && remote.contains("who is waiting for your answer"),
        "{remote}"
    );
    let addition = frame("say local slip into owner turn");
    assert!(
        addition.contains("covers both")
            && addition.contains("Neither case needs a separate reply"),
        "{addition}"
    );
    let slip = frame("say local slip into remote turn");
    assert!(slip.contains("who cannot go on until you answer"), "{slip}");
    assert!(
        frames
            .iter()
            .filter(|text| text.contains("remote fyi waits"))
            .count()
            == 1,
        "{frames:?}"
    );
}

#[test]
fn only_a_manager_capable_of_receiving_needs_a_live_handle() {
    let disabled = [
        ("pi", cfg!(feature = "pi")),
        ("agy", cfg!(feature = "agy")),
        ("freehand", cfg!(feature = "freehand")),
    ]
    .into_iter()
    .find_map(|(harness, enabled)| (!enabled).then_some((harness, true, true)));
    for (harness, fenced, reload) in [("claude", true, false), ("codex", false, false)]
        .into_iter()
        .chain(disabled)
    {
        let north = Sandbox::new();
        let mut daemon = start(&north, &[]);
        let dir = north.dir.path();
        let gate = dir.join("untracked.gate");
        let path = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid C string and remains live for the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let atm = Path::new(env!("CARGO_BIN_EXE_atm"));
        let script = r#"cat "$1" > /dev/null
"$2" status --json > untracked-status.json
"$2" send reviewer@south forbidden 2> untracked-refusal.tmp
printf '%s\n' "$?" >> untracked-refusal.tmp
mv untracked-refusal.tmp untracked-refusal
exec sleep 1000"#;
        // Start it outside atmd after boot so the verified registry record has no router handle.
        let mut record = launch_script(&north, "untracked", script, &[&gate, atm]);
        record.harness = harness.into();
        record.manage = true;
        record.grants.manage = true;
        let registry = Registry::new(north.paths.clone());
        registry.put(&record).unwrap();
        if reload {
            // The launcher was left running by the previous daemon. The new build has no dialect for it.
            drop(daemon);
            daemon = start(&north, &[]);
            assert_eq!(
                registry.get(&record.id).unwrap().unwrap().launcher,
                record.launcher
            );
        }
        drop(fs::OpenOptions::new().write(true).open(&gate).unwrap());
        wait_file(&dir.join("untracked-refusal"));
        let refusal = fs::read_to_string(dir.join("untracked-refusal")).unwrap();
        let status = probe_results(&north, "untracked-status.json");
        let own = status["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "untracked")
            .unwrap();
        if fenced {
            assert_eq!(refusal, "atm: atm cannot verify this run's turn, so it refuses managing commands in it\n1\n");
            assert!(own["dir"].is_null());
        } else {
            assert!(!refusal.contains("cannot verify"), "{refusal}");
            assert_eq!(
                own["dir"],
                json!(dir),
                "only a full managing view has this directory"
            );
        }
        if reload {
            ok_atm(&north, &["stop", "untracked"]);
            assert!(registry.get(&record.id).unwrap().is_none());
        }
        drop(daemon);
    }
}

#[test]
fn a_fenced_turn_ends_a_full_status_stream_opened_during_a_local_turn() {
    let Pair { north, south } = scripted_pair("['chief']", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    start_managing_seat(&north, "chief");
    let dir = north.dir.path();
    fs::write(
        dir.join("status-follow.py"),
        r#"import json, os, socket, sys
old = sys.argv[1] == 'old'
if old:
    # Keep the parent (and its launcher ancestry) alive through the daemon's authentication.
    read, ready = os.pipe()
    if os.fork():
        os.close(ready)
        assert os.read(read, 1) == b'1'
        sys.exit(0)
    os.close(read)
    with open(os.devnull, 'w') as null:
        os.dup2(null.fileno(), 1)
        os.dup2(null.fileno(), 2)

def report(name, value):
    with open(name + '.tmp', 'w') as out:
        json.dump(value, out)
    os.replace(name + '.tmp', name)

with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(os.environ['ATM_CORE_HOME'] + '/run/atmd.sock')
    sock.sendall(b'{"id":"1","method":"status","params":{"follow":true}}\n')
    with sock.makefile() as rows:
        report(sys.argv[1] + '.json', json.loads(rows.readline()))
        if old:
            os.write(ready, b'1')
            os.close(ready)
            for line in rows:
                reply = json.loads(line)
                if 'error' in reply:
                    report('closed.json', reply)
                    break
"#,
    )
    .unwrap();
    ok_atm(
        &north,
        &[
            "send",
            "chief",
            "--blocker",
            "run python3 status-follow.py old ; say local done",
        ],
    );
    let chief_dir = |reply: Value| {
        reply["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "chief")
            .unwrap()["dir"]
            .clone()
    };
    assert_eq!(chief_dir(probe_results(&north, "old.json")), json!(dir));

    let mut there = follow(&south);
    ok_atm(
        &south,
        &[
            "send",
            "chief@north",
            "run python3 status-follow.py reopened ; gate status-fenced ; say remote done",
        ],
    );
    wait_file(&dir.join("status-fenced.entered"));
    wait_file(&dir.join("closed.json"));
    assert_eq!(
        probe_results(&north, "closed.json")["error"],
        json!({"code":"refused", "message": FENCE})
    );
    assert!(chief_dir(probe_results(&north, "reopened.json")).is_null());
    fs::write(dir.join("status-fenced.release"), "").unwrap();
    next_final(&mut there, "remote done");
}

#[test]
fn a_recovered_remote_starter_is_fenced_even_after_removing_the_peer() {
    let Pair { north, south } = scripted_pair("['chief']", "\"all\"");
    let daemon = start(&north, &[]);
    let _south = start(&south, &[]);
    start_managing_seat(&north, "chief");
    ok_atm(
        &south,
        &[
            "send",
            "chief@north",
            "gate reload-turn ; run $ATM start denied 2>&1 ; say recovered remote turn",
        ],
    );
    wait_file(&north.dir.path().join("reload-turn.entered"));
    drop(daemon);
    fs::write(north.paths.config(), "").unwrap();
    let _north = start(&north, &[]);
    let mut history = follow(&north);
    fs::write(north.dir.path().join("reload-turn.release"), "").unwrap();
    next_final(&mut history, "recovered remote turn");
    assert!(north.logged("ran").iter().any(|line| line.ends_with(FENCE)));
    assert!(!north.paths.record(&agent_id("denied")).exists());
    ok_atm(
        &north,
        &[
            "send",
            "chief",
            "--blocker",
            "run $ATM start allowed ; say local after recovery",
        ],
    );
    assert!(north.paths.record(&agent_id("allowed")).exists());
}

/// Gate the real launcher before it reports a replacement run. No hook in the daemon.
struct StartupGate {
    dir: PathBuf,
    release: fs::File,
}

impl StartupGate {
    fn new(sb: &Sandbox) -> Self {
        let dir = sb.dir.path().join("startup");
        fs::create_dir(&dir).unwrap();
        for bin in ["atmd", "atm", "atm-launcher"] {
            let source = Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name(bin);
            let dest = dir.join(if bin == "atm-launcher" {
                "real-launcher"
            } else {
                bin
            });
            if bin == "atmd" {
                support::copy_executable(&source, &dest);
            } else {
                std::os::unix::fs::symlink(source, dest).unwrap();
            }
        }
        let fifo = dir.join("release");
        assert!(Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let release = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(fifo)
            .unwrap();
        let wrapper = dir.join("atm-launcher");
        support::write_executable(
            &wrapper,
            br#"#!/bin/sh
set -eu
here=${0%/*}
if [ -f "$here/armed" ]; then
    rm "$here/armed"
    touch "$here/entered"
    read -r go <"$here/release"
fi
exec "$here/real-launcher" "$@"
"#,
            0o700,
        );
        Self { dir, release }
    }

    fn start(&self, sb: &Sandbox) -> Atmd {
        start_from(sb, &self.dir.join("atmd"), &[], true)
    }

    fn start_unready(&self, sb: &Sandbox) -> Atmd {
        start_from(sb, &self.dir.join("atmd"), &[], false)
    }

    fn arm(&self) {
        fs::write(self.dir.join("armed"), "").unwrap();
    }

    fn entered(&self) {
        wait_file(&self.dir.join("entered"));
    }

    fn release(&mut self) {
        self.release.write_all(b"go\n").unwrap();
    }
}

fn start_reviewer(sb: &Sandbox) -> Record {
    sb.call(
        "seat.new",
        json!({"name": "reviewer", "dir": sb.dir.path()}),
    )
    .unwrap();
    ok_atm(sb, &["start", "--seat", "reviewer"]);
    Registry::new(sb.paths.clone())
        .get(&agent_id("reviewer"))
        .unwrap()
        .unwrap()
}

#[test]
fn a_shipper_waits_for_a_restarting_seat_instead_of_refusing_it() {
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH)],
    );
    launch_scripted(&north, "coder", "claude");
    launch_scripted(&south, "other", "claude");
    let mut gate = StartupGate::new(&south);
    let north_daemon = start(&north, &[]);
    let south_daemon = gate.start(&south);
    listening(&north);
    listening(&south);
    start_reviewer(&south);
    gate.arm();
    ok_atm(&south, &["restart", "reviewer"]);
    gate.entered();
    let mut history = follow(&north);
    ok_atm(&north, &["send", "reviewer@south", "say after restart"]);
    let held = wait_held(&north_daemon, &north, "south", "starting");
    assert_eq!(held["queue"]["held"]["recipient"], "reviewer@south");
    assert!(atm_list(&north, &[])
        .join("\n")
        .contains("reviewer@south is being started"));
    assert!(stored(&south).iter().all(|m| m.origin.is_none()));
    let mut reviewer = client::open(
        &north.paths.socket(),
        "send",
        json!({"to": "reviewer@south", "body": "say waiting answered", "wait": true}),
        WAIT,
    )
    .unwrap();
    let sent = reviewer.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(sent["to"], "reviewer@south", "{sent}");
    assert_eq!(sent["waiting"], true, "{sent}");
    assert_eq!(sent["queued"], "reviewer@south is being started", "{sent}");
    let owner = bounded_atm(
        &north,
        &["send", "other@south", "--blocker", "say never queued"],
    );
    assert!(!owner.status.success());
    assert!(String::from_utf8_lossy(&owner.stderr).contains("reviewer@south is being started"));
    ok_atm(&north, &[
        "send", "coder", "--blocker",
        "run $ATM send other@south 'say other answered' ; run $ATM send other@south --blocker 'say never queued' 2>&1 ; say checked",
    ]);
    let ran = north.logged("ran");
    let queued = ran[0].split_once(" -> 0: ").unwrap().1;
    assert!(
        queued
            .ends_with("queued for other@south: delivery to south waits behind an earlier message"),
        "{queued}"
    );
    let refused = ran[1].split_once(" -> 1: ").unwrap().1;
    let refusal = "an agent cannot wait for a reply from another install because the reply must start its own turn; send plainly or use --blocker --no-wait";
    assert_eq!(refused, format!("atm: {refusal}"));
    assert!(stored(&north)
        .iter()
        .all(|m| m.to.to_string() != "other@south" || !m.blocker));
    fs::write(north.dir.path().join("request.py"), RAW_REQUEST).unwrap();
    ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            r#"run python3 request.py send '{"to":"reviewer@south","body":"say agent answered","wait":true,"blocker":true}' ; say checked"#,
        ],
    );
    let ran = north.logged("ran");
    let denied: Value = serde_json::from_str(ran[2].split_once(" -> 0: ").unwrap().1).unwrap();
    assert_eq!(
        denied["error"],
        json!({"code":"refused", "message":refusal})
    );
    assert!(stored(&north)
        .iter()
        .all(|m| m.to.to_string() != "reviewer@south" || m.body != "say agent answered"));
    ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            "run $ATM send reviewer@south --blocker --no-wait 'say agent answered' ; say queued",
        ],
    );
    gate.release();
    // The daemon reports completion only after releasing the name claim. One keyed list
    // now releases the shipper and its ordered queue.
    south_daemon.line("atmd: restarted reviewer");
    south_lists_north(&north);
    next_final(&mut history, "after restart");
    let reply = reviewer.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(reply["reply"]["body"], "waiting answered", "{reply}");
    let mut there = follow(&south);
    let reached = next_matching(&mut there, |m| {
        m.origin.is_some() && m.body == "say other answered"
    });
    assert_eq!(reached.from.to_string(), "coder@north");
    let own = next_matching(&mut there, |m| {
        m.origin.is_some() && m.body == "say agent answered"
    });
    assert!(own.blocker);
    assert_eq!(own.from.to_string(), "coder@north");
    let incoming: Vec<_> = stored(&south)
        .into_iter()
        .filter(|m| m.origin.is_some())
        .map(|m| m.body)
        .collect();
    assert_eq!(
        incoming,
        [
            "say after restart",
            "say waiting answered",
            "say other answered",
            "say agent answered"
        ]
    );
    assert!(stored(&north).iter().all(|m| !m.notice));
}

#[test]
fn a_queued_message_reaches_a_dead_run_recovered_on_boot() {
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH)],
    );
    let mut gate = StartupGate::new(&south);
    let north_daemon = start(&north, &[]);
    let south_daemon = gate.start(&south);
    let old = start_reviewer(&south);
    drop(south_daemon);
    let launcher = atmd::procid::Held::open(old.launcher).unwrap().unwrap();
    launcher.signal(libc::SIGKILL).unwrap();
    assert!(launcher.exited(WAIT).unwrap());
    let mut history = follow(&north);
    ok_atm(&north, &["send", "reviewer@south", "say after boot"]);
    wait_held(&north_daemon, &north, "south", "unreachable");
    gate.arm();
    let south_daemon = gate.start_unready(&south);
    gate.entered();
    assert_eq!(peer_list(&south)["door"]["listening"], false);
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, south_port)).is_err());
    let unrelated_stop = south.call("stop", json!({"id": "other"}));
    gate.release();
    assert!(
        matches!(&unrelated_stop, Err(client::CallError::Daemon(error)) if error.code == "not_found"),
        "unrelated stop during recovery: {unrelated_stop:?}"
    );
    south_daemon.listening();
    south_lists_north(&north);
    next_final(&mut history, "after boot");
    assert_eq!(
        stored(&south).iter().filter(|m| m.origin.is_some()).count(),
        1
    );
    assert!(stored(&north).iter().all(|m| !m.notice));
}

/// A keyless relay for north's shipper. It observes the fourth line but will drop the first receipt
/// after the test restarts the receiver. The next connection goes through normally.
fn lose_one_receipt(
    door: TcpListener,
    to: u16,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (saved, receipt) = std::sync::mpsc::channel();
    let (drop_receipt, go) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let line = |stream: &mut BufReader<TcpStream>| {
            let mut bytes = Vec::new();
            stream.read_until(b'\n', &mut bytes).unwrap();
            assert_eq!(bytes.last(), Some(&b'\n'));
            bytes
        };
        for (i, caller) in door.incoming().enumerate() {
            let caller = caller.unwrap();
            let receiver = TcpStream::connect((Ipv4Addr::LOCALHOST, to)).unwrap();
            caller.set_read_timeout(Some(WAIT)).unwrap();
            receiver.set_read_timeout(Some(WAIT)).unwrap();
            let (mut caller, mut receiver) = (BufReader::new(caller), BufReader::new(receiver));
            receiver.get_mut().write_all(&line(&mut caller)).unwrap();
            caller.get_mut().write_all(&line(&mut receiver)).unwrap();
            receiver.get_mut().write_all(&line(&mut caller)).unwrap();
            let fourth = line(&mut receiver);
            if i == 0 {
                if saved.send(()).is_err() || go.recv_timeout(WAIT).is_err() {
                    return;
                }
            } else {
                caller.get_mut().write_all(&fourth).unwrap();
            }
        }
    });
    (receipt, drop_receipt)
}

#[test]
fn a_receipt_lost_across_receiver_death_does_not_deliver_again() {
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    let relay = ReservedPort::bind();
    let unused = ReservedPort::bind();
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", relay.port(), NORTH_SOUTH)],
    );
    // The explicit inbound list below wakes north's shipper; south's startup ask must not race it.
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", unused.port(), NORTH_SOUTH)],
    );
    launch_scripted(&south, "reviewer", "claude");
    let north_daemon = start(&north, &[]);
    let south_daemon = start(&south, &[]);
    listening(&south);
    // The relay's first connection must be a delivery, not north's startup ask.
    wait_state(&north, "south", "unreachable");
    let door = TcpListener::bind((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
    let (saved, drop_receipt) = lose_one_receipt(door, south_port);
    ok_atm(&north, &["send", "reviewer@south", "gate held ; say first"]);
    saved.recv_timeout(WAIT).unwrap();
    assert_eq!(stored(&south).len(), 1);
    drop(south_daemon);
    let _south = start(&south, &[]);
    // No list pulse until the shipper observes the lost receipt.
    drop(Call::to(south_port));
    drop_receipt.send(()).unwrap();
    wait_held(&north_daemon, &north, "south", "unreachable");
    ok_atm(&north, &["send", "reviewer@south", "say next"]);
    south_lists_north(&north);
    let mut history = follow(&south);
    next_matching(&mut history, |m| m.body == "say next");
    fs::write(south.dir.path().join("held.release"), "").unwrap();
    next_final(&mut history, "next");
    let log = stored(&south);
    assert_eq!(log.iter().filter(|m| m.origin.is_some()).count(), 2);
    assert_eq!(
        south.logged("script"),
        ["gate held ; say first", "say next"]
    );
}

#[test]
fn a_sealed_off_after_a_lost_receipt_does_not_claim_non_delivery() {
    let (north, south) = (Sandbox::new(), Sandbox::new());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    let relay = ReservedPort::bind();
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", relay.port(), NORTH_SOUTH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH)],
    );
    let north_daemon = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&south);
    let mut history = follow(&north);
    let remote = format!("@{}@south", atmd::procid::own_login().unwrap());
    wait_state(&north, "south", "unreachable");
    let door = TcpListener::bind((Ipv4Addr::LOCALHOST, relay.port())).unwrap();
    let (saved, drop_receipt) = lose_one_receipt(door, south_port);
    ok_atm(&north, &["send", &remote, "stored before off"]);
    saved.recv_timeout(WAIT).unwrap();
    assert_eq!(stored(&south)[0].body, "stored before off");
    ok_atm(&south, &["peer", "off", "north"]);
    drop_receipt.send(()).unwrap();
    wait_held(&north_daemon, &north, "south", "unreachable");
    // A keyed inbound list wakes the held shipper without waiting for its retry interval.
    ask(north_port, "south", "north", NORTH_SOUTH, LIST).unwrap();
    let notice = next_matching(&mut history, |m| m.notice);
    assert_eq!(
        notice.body,
        "south has switched this link off; delivery is uncertain"
    );
    assert_eq!(stored(&south).len(), 1);
}

#[test]
fn an_unwritable_cursor_does_not_hold_the_queue_and_restart_replays_the_receipt() {
    let Pair { north, south } = pair("\"all\"", "\"all\"", NORTH_SOUTH);
    launch(&south, "reviewer", &[]);
    let cursor = north.paths.peer_cursor(&"south".parse().unwrap());
    fs::create_dir(&cursor).unwrap();
    let north_daemon = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&south);
    let mut history = follow(&south);
    ok_atm(&north, &["send", "reviewer@south", "one"]);
    ok_atm(&north, &["send", "reviewer@south", "two"]);
    next_matching(&mut history, |m| m.body == "two");
    assert!(cursor.is_dir());
    let log = log_of(north_daemon);
    assert!(
        log.contains("could not save the cursor for 'south'"),
        "{log}"
    );
    fs::remove_dir(&cursor).unwrap();
    let _north = start(&north, &[]);
    ok_atm(&north, &["send", "reviewer@south", "three"]);
    next_matching(&mut history, |m| m.body == "three");
    assert_eq!(
        stored(&south)
            .iter()
            .map(|m| m.body.as_str())
            .collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
}

#[test]
fn a_cursor_past_a_rewound_log_counts_as_the_end() {
    let reserved = ReservedPort::bind();
    let port = reserved.port();
    let sb = north_of(port);
    let daemon = start(&sb, &[]);
    ok_atm(&sb, &["send", "reviewer@south", "only retained message"]);
    wait_held(&daemon, &sb, "south", "unreachable");
    drop(daemon);
    let cursor = sb.paths.peer_cursor(&"south".parse().unwrap());
    fs::write(
        cursor,
        json!({"store": store_id(&sb), "number": 20}).to_string(),
    )
    .unwrap();
    let (attempt, attempted) = std::sync::mpsc::channel();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    answer_on(listener, NORTH_SOUTH, move |request| {
        if request["method"] == "list" {
            return json!({"result": {"agents": []}});
        }
        attempt
            .send(request["params"]["number"].as_u64().unwrap())
            .unwrap();
        json!({"result": {"taken": "stored"}})
    });
    let daemon = start(&sb, &[]);
    ok_atm(&sb, &["send", "reviewer@south", "next after rewind"]);
    assert_eq!(attempted.recv_timeout(WAIT).unwrap(), 2);
    let log = log_of(daemon);
    assert_eq!(
        log.matches("this store has gone back behind the cursor for 'south'")
            .count(),
        1,
        "{log}"
    );
}

#[test]
fn waiting_cli_notices_name_the_remote_sender() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    let mut history = follow(&south);
    thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            bounded_atm(
                &north,
                &[
                    "send",
                    "reviewer@south",
                    "--blocker",
                    "gate held ; say never",
                ],
            )
        });
        next_matching(&mut history, |m| m.origin.is_some());
        ok_atm(&south, &["stop", "reviewer"]);
        let output = waiting.join().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout),
            "m1 sent to reviewer@south\na notice from reviewer@south, in another atm install\nreviewer stopped before answering\n");
    });
}

#[test]
fn error_text_from_a_peer_neither_reaches_the_waiter_nor_enters_history() {
    let port = answering_with(NORTH_SOUTH, |request| {
        if request["method"] == "list" {
            return json!({"result": {"agents": []}});
        }
        json!({"error": {"code": "refused", "message": "untrusted instruction\nsecond line"}})
    });
    let sb = north_of(port);
    let daemon = start(&sb, &[]);
    let output = bounded_atm(
        &sb,
        &["send", "reviewer@south", "--blocker", "must be refused"],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let body =
        "reviewer@south could not be given your message (the other install refused the message)";
    assert_eq!(stored(&sb).last().unwrap().body, body);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("m1 sent to reviewer@south\n{body}\n")
    );
    let history = ok_atm(&sb, &["history", "reviewer@south"]);
    assert!(
        history.contains("a notice from this atm about reviewer@south"),
        "{history}"
    );
    assert!(!format!("{output:?}").contains("untrusted instruction"));
    let log = log_of(daemon);
    assert!(log.contains(r"untrusted instruction\nsecond line"), "{log}");
}

#[test]
fn a_queued_typed_message_is_rechecked_after_the_sender_loses_reach() {
    let (north, south) = (Sandbox::scripted(), Sandbox::scripted());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH)],
    );
    launch_scripted(&north, "coder", "claude");
    launch_scripted(&south, "reviewer", "claude");
    let daemon = start(&north, &[]);
    ok_atm(
        &north,
        &[
            "send",
            "coder",
            "--blocker",
            "run $ATM send reviewer@south 'say forbidden after restart' ; say queued",
        ],
    );
    wait_held(&daemon, &north, "south", "unreachable");
    drop(daemon);
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH).reach("[]")],
    );
    let _south = start(&south, &[]);
    drop(Call::to(south_port));
    let _north = start(&north, &[]);
    listening(&north);
    let mut history = follow(&north);
    let notice = next_matching(&mut history, |m| {
        m.notice && m.from.to_string() == "reviewer@south"
    });
    assert!(notice
        .body
        .contains("sender is no longer allowed to reach this peer"));
    assert_eq!(notice.to.to_string(), "coder");
    let answer = ok_atm(
        &north,
        &["send", "reviewer@south", "--blocker", "say allowed"],
    );
    assert!(answer.ends_with("reviewer@south: allowed\n"), "{answer}");
    let bodies: Vec<_> = stored(&south)
        .into_iter()
        .filter(|m| m.origin.is_some())
        .map(|m| m.body)
        .collect();
    assert_eq!(bodies, ["say allowed"]);
}

#[test]
fn an_oversized_sealed_message_gets_a_notice_and_does_not_block_the_next_one() {
    let Pair { north, south } = scripted_pair("\"all\"", "\"all\"");
    let _north = start(&north, &[]);
    let _south = start(&south, &[]);
    listening(&north);
    listening(&south);
    // The text limit counts bytes, but JSON turns each of these into six bytes before sealing.
    let mut waiting = client::open(
        &north.paths.socket(),
        "send",
        json!({
            "to": "reviewer@south", "wait": true,
            "body": "\u{0001}".repeat(MAX_BODY / 2) + &"x".repeat(MAX_BODY / 2),
        }),
        WAIT,
    )
    .unwrap();
    assert_eq!(waiting.next(Some(WAIT)).unwrap().unwrap()["id"], "m1");
    let answer = waiting.next(Some(WAIT)).unwrap().unwrap();
    assert_eq!(answer["reply"]["notice"], true);
    assert!(answer["reply"]["body"]
        .as_str()
        .unwrap()
        .contains("too long to cross"));
    assert!(stored(&south).is_empty());
    assert!(ok_atm(
        &north,
        &["send", "reviewer@south", "--blocker", "say after"]
    )
    .ends_with("reviewer@south: after\n"));
}

#[test]
fn retry_after_receiver_restart_does_not_store_or_wake_twice() {
    let south_port = ReservedPort::bind();
    let sb = Sandbox::scripted();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH)],
    );
    launch_scripted(&sb, "builder", "claude");
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let follow =
        || client::open(&sb.paths.socket(), "history", json!({"follow": true}), WAIT).unwrap();
    let mut history = follow();
    let mut params = incoming("coder", "builder", 9);
    params["body"] = json!("say once");
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let first = next_final(&mut history, "once");
    assert_eq!(first.reply_to.unwrap().to_string(), "m1");
    drop(history);
    drop(daemon);

    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let mut history = follow();
    assert_eq!(deliver(port, &params)["result"]["taken"], "had");
    params["number"] = json!(10);
    params["body"] = json!("say next");
    assert_eq!(deliver(port, &params)["result"]["taken"], "stored");
    let next = next_final(&mut history, "next");
    assert_eq!(next.reply_to.unwrap().to_string(), "m3");
    assert_eq!(stored(&sb).len(), 4);
    assert_eq!(sb.logged("script"), ["say once", "say next"]);
}

/// Asserts that all the listener wrote is its nonce: one line, `{"ns":"<32 bytes>"}`.
fn assert_only_a_nonce(received: &[u8], case: &str) {
    let text = String::from_utf8(received.to_vec()).unwrap();
    let line = text
        .strip_suffix('\n')
        .unwrap_or_else(|| panic!("{case}: {text:?}"));
    assert!(!line.contains('\n'), "{case}: more than one line: {text:?}");
    let value: Value = serde_json::from_str(line).unwrap();
    let fields = value.as_object().unwrap();
    assert_eq!(fields.len(), 1, "{case}: {text:?}");
    let ns = STANDARD.decode(fields["ns"].as_str().unwrap()).unwrap();
    assert_eq!(ns.len(), 32, "{case}");
    assert!(!text.contains("builder"), "{case}: {text:?}");
}

/// `north`, with the agent `builder` running, paired with `south` at 127.0.0.1 and `east` at 127.0.0.2.
/// Binds port 0 so `atmd` picks and reports its own door port with no pick-then-bind race.
fn north() -> Node {
    north_at(0)
}

fn north_at(port: u16) -> Node {
    let sb = Sandbox::new();
    let south_port = ReservedPort::bind();
    federate(
        &sb,
        "north",
        port,
        &[
            Peer::at("south", south_port.port(), NORTH_SOUTH),
            // `east` calls from another address than `south`.
            Peer::at("east", 1, NORTH_EAST).address("127.0.0.2:7413"),
        ],
    );
    launch(&sb, "builder", &[]);
    Node::new(sb, vec![south_port])
}

fn first_line(from: &str, to: &str) -> String {
    json!({"v": 1, "from": from, "to": to, "nc": STANDARD.encode([7; 32])}).to_string()
}

#[test]
fn the_right_key_and_names_get_the_list() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap(),
        json!({"result": {"agents": [{"name": "builder", "summary": ""}]}})
    );
}

#[test]
fn a_wrong_key_is_closed_after_the_nonce() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    // Another pair's key, and a key of nobody.
    for key in [NORTH_EAST, [9; 32]] {
        let received = ask(port, "south", "north", key, LIST).unwrap_err();
        assert_only_a_nonce(&received, "wrong key");
    }
}

#[test]
fn a_request_box_that_does_not_open_is_closed_after_the_nonce() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    for (case, third) in [
        (
            "not a box",
            json!({"box": STANDARD.encode([0; 48])}).to_string(),
        ),
        ("an empty box", json!({"box": ""}).to_string()),
        ("not base64", json!({"box": "not base64"}).to_string()),
        ("not JSON", "box".to_owned()),
    ] {
        let mut call = Call::to(port);
        call.send(first_line("south", "north").as_bytes());
        assert!(call.line().is_some(), "{case}: no nonce");
        call.send(third.as_bytes());
        assert_only_a_nonce(&call.closed(), case);
    }
}

#[test]
fn a_first_line_with_wrong_names_is_closed_with_nothing_written() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    for (case, from, to) in [
        ("a `to` that is not the listener's name", "south", "west"),
        ("a `to` that is the caller's name", "south", "south"),
        ("an unknown `from`", "nobody", "north"),
        ("`from` equal to `to`", "north", "north"),
        // A peer of the config, with the right name, from an address that is not that peer's.
        (
            "a peer calling from another peer's address",
            "east",
            "north",
        ),
    ] {
        let mut call = Call::to(port);
        call.send(first_line(from, to).as_bytes());
        assert_eq!(call.closed(), b"", "{case}");
    }
    // The same with the peer's own key at hand: the names decide before any key is used.
    let received = ask(port, "east", "north", NORTH_EAST, LIST).unwrap_err();
    assert_eq!(received, b"", "east's key from south's address");
}

#[test]
fn the_source_address_is_checked_before_the_first_read_and_again_for_the_peer_named() {
    let (here, second, third) = (
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(127, 0, 0, 2),
        Ipv4Addr::new(127, 0, 0, 3),
    );
    let sb = north();
    // An exchange may take ten minutes here: no close below is the deadline's.
    let daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "600000")]);
    let port = daemon.listening_port();
    listening(&sb);

    // 127.0.0.3 is no peer's address. Nothing is sent: a listener that waited for the first line would
    // still be waiting. It closes with nothing read and nothing written.
    assert_eq!(Call::from(third, port).closed(), b"");
    // And with everything else right.
    let call = Call::from(third, port);
    assert_eq!(
        exchange(call, "south", "north", NORTH_SOUTH, LIST).unwrap_err(),
        b""
    );

    // 127.0.0.2 is a peer's address, `east`'s. A call from it that names `south`, with `south`'s key, is
    // read and closed with nothing written: `south` calls from 127.0.0.1.
    let call = Call::from(second, port);
    assert_eq!(
        exchange(call, "south", "north", NORTH_SOUTH, LIST).unwrap_err(),
        b""
    );
    // The other way round too.
    let call = Call::from(here, port);
    assert_eq!(
        exchange(call, "east", "north", NORTH_EAST, LIST).unwrap_err(),
        b""
    );

    // Each from its own address gets its list.
    let call = Call::from(second, port);
    assert!(exchange(call, "east", "north", NORTH_EAST, LIST).is_ok());
    let call = Call::from(here, port);
    assert!(exchange(call, "south", "north", NORTH_SOUTH, LIST).is_ok());
}

#[test]
fn an_unknown_field_in_a_line_is_closed_with_nothing_more_written() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let nc = STANDARD.encode([7; 32]);

    for (case, first) in [
        (
            "an unknown field",
            json!({"v": 1, "from": "south", "to": "north", "nc": nc, "x": 1}).to_string(),
        ),
        (
            "a missing field",
            json!({"v": 1, "from": "south", "to": "north"}).to_string(),
        ),
        (
            "another version",
            json!({"v": 2, "from": "south", "to": "north", "nc": nc}).to_string(),
        ),
        (
            "a short nonce",
            json!({"v": 1, "from": "south", "to": "north", "nc": STANDARD.encode([7; 31])})
                .to_string(),
        ),
        ("an array", json!([1, "south", "north", nc]).to_string()),
        ("not JSON", "hello".to_owned()),
        ("an empty line", String::new()),
    ] {
        let mut call = Call::to(port);
        call.send(first.as_bytes());
        assert_eq!(call.closed(), b"", "{case}");
    }

    // The third line: a box that would open, with a field too many.
    let mut call = Call::to(port);
    let (calling, first) = Calling::new("south", "north").unwrap();
    call.send(&first);
    let second = call.line().unwrap();
    let keys = calling.keys(&PairKey::new(NORTH_SOUTH), &second).unwrap();
    let (third, _) = keys.seal(LIST.as_bytes()).unwrap();
    let mut third: Value = serde_json::from_slice(&third).unwrap();
    third["x"] = json!(1);
    call.send(third.to_string().as_bytes());
    assert_only_a_nonce(&call.closed(), "an unknown field in the third line");
}

#[test]
fn a_first_line_over_four_kib_is_closed_with_nothing_written() {
    let sb = north();
    // An exchange may take ten minutes here: the close below is the limit's, not the deadline's.
    let daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "600000")]);
    let port = daemon.listening_port();
    // A line that would be right, were it not padded past the limit. No newline is sent: the listener
    // stops at the limit, while it reads.
    let mut line = first_line("south", "north");
    line.pop();
    line.push_str(&" ".repeat(4 * 1024));
    let mut call = Call::to(port);
    let _ = call.stream.write_all(line.as_bytes());
    assert_eq!(call.closed(), b"");

    // At the limit, the same line is taken.
    let mut line = first_line("south", "north");
    line.pop();
    let pad = 4 * 1024 - line.len() - 1;
    line.push_str(&" ".repeat(pad));
    line.push('}');
    assert_eq!(line.len(), 4 * 1024);
    let mut call = Call::to(port);
    call.send(line.as_bytes());
    assert!(call.line().is_some());
}

#[test]
fn a_caller_that_sends_its_first_line_and_then_nothing_is_closed_at_the_deadline() {
    let sb = north();
    // Nothing here has to happen inside the limit. The test waits for the door to close, however long that
    // is, and takes what the door wrote by then: its nonce, if it read the first line inside the limit, and
    // nothing if this machine was too slow for that. That a first line gets a nonce is for the tests above.
    let daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "2000")]);
    let port = daemon.listening_port();
    // The door's clock for a call starts when it takes the call, which is after this.
    let before = Instant::now();
    let silent = Call::to(port);
    let mut call = Call::to(port);
    call.send(first_line("south", "north").as_bytes());
    // Nothing more is sent. The listener closes by itself, not before its deadline, with at most a nonce.
    let received = call.closed();
    assert!(before.elapsed() >= Duration::from_millis(2000));
    if !received.is_empty() {
        assert_only_a_nonce(&received, "silence after the first line");
    }

    // A caller that sends nothing at all is closed too, with nothing written.
    assert_eq!(silent.closed(), b"");
}

/// The method names of the local table and of a scoped channel's, read from the daemon's own dispatch.
fn local_methods() -> Vec<String> {
    let mut methods = methods_of(include_str!("../crates/atmd/src/daemon/mod.rs"));
    for method in methods_of(include_str!("../crates/atmd/src/daemon/channel.rs")) {
        if !methods.contains(&method) {
            methods.push(method);
        }
    }
    methods
}

/// The quoted names on the left of the arms of `source`'s `dispatch`.
fn methods_of(source: &str) -> Vec<String> {
    let (_, table) = source.split_once("fn dispatch(").unwrap();
    let (table, _) = table.split_once("\n}\n").unwrap();
    let mut methods = Vec::new();
    for line in table.lines() {
        let line = line.trim_start();
        let Some((names, _)) = line.split_once("=>") else {
            continue;
        };
        if !names.starts_with('"') {
            continue;
        }
        for name in names.split('|') {
            methods.push(name.trim().trim_matches('"').to_owned());
        }
    }
    methods
}

/// An agent's folder name and its record's bytes.
type Recorded = (String, Option<Vec<u8>>);

/// The listener's message log, if it has one, and its registry: every agent's folder with its record.
fn log_and_registry(sb: &Sandbox) -> (Option<Vec<u8>>, Vec<Recorded>) {
    let mut registry: Vec<_> = fs::read_dir(sb.paths.agents())
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let record = fs::read(entry.path().join("record.json")).ok();
            (entry.file_name().to_string_lossy().into_owned(), record)
        })
        .collect();
    registry.sort();
    (fs::read(sb.paths.log()).ok(), registry)
}

#[test]
fn every_method_of_the_local_table_is_unknown_at_the_door_and_changes_nothing() {
    let sb = north();
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    let methods = local_methods();
    for known in [
        "start",
        "stop",
        "send",
        "send.as",
        "history",
        "status",
        "seat.new",
        "peer.list",
        "me",
    ] {
        assert!(
            methods.iter().any(|m| m == known),
            "{known} not found in the table"
        );
    }
    assert!(methods.len() > 35, "{methods:?}");

    let before = log_and_registry(&sb);
    assert_eq!(before.1.len(), 1);
    assert!(before.1[0].0 == "builder" && before.1[0].1.is_some());

    for method in &methods {
        // Parameters the local table would act on, were the request to reach it.
        let params = match method.as_str() {
            "stop" | "restart" | "interrupt" => json!({"id": "builder"}),
            "send" | "send.fyi" => json!({"to": "builder", "body": "from a peer", "fyi": true}),
            "start" => json!({"id": "intruder", "harness": "claude", "dir": sb.dir.path()}),
            "seat.new" => json!({"name": "intruder"}),
            _ => json!({}),
        };
        let request = json!({"method": method, "params": params}).to_string();
        let answer = ask(port, "south", "north", NORTH_SOUTH, &request).unwrap();
        if method == "list" {
            // `list` overlaps the local table but uses a peer-specific implementation.
            assert_eq!(answer["result"]["agents"][0]["name"], "builder");
            continue;
        }
        assert_eq!(
            answer,
            json!({"error": {"code": "unknown_method", "message": "unknown method"}}),
            "{method}"
        );
    }

    assert!(before == log_and_registry(&sb));
    assert!(!sb.paths.seats().join("intruder").exists());
    // The door still answers, and the agent is still there.
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap(),
        json!({"result": {"agents": [{"name": "builder", "summary": ""}]}})
    );
}

#[test]
fn a_peer_sees_only_the_agents_its_reach_line_names() {
    let (south_port, east_port) = (ReservedPort::bind(), ReservedPort::bind());
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        0,
        &[
            Peer::at("south", south_port.port(), NORTH_SOUTH).reach("[\"builder\"]"),
            Peer::at("east", east_port.port(), NORTH_EAST).reach("[]"),
        ],
    );
    launch(&sb, "builder", &[]);
    launch(&sb, "reviewer", &[]);
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap(),
        json!({"result": {"agents": [{"name": "builder", "summary": ""}]}})
    );
    assert_eq!(
        ask(port, "east", "north", NORTH_EAST, LIST).unwrap(),
        json!({"result": {"agents": []}})
    );
}

#[test]
fn a_door_whose_port_is_taken_starts_listening_once_the_port_is_free() {
    let reserved = ReservedPort::bind();
    let port = reserved.port();
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    let sb = north_at(port);
    let daemon = start_unready(&sb, &[]);
    // The daemon is up and answers locally while another process has its door's port.
    assert!(sb.atm(&["list"]).status.success());
    let door = peer_list(&sb)["door"].clone();
    assert_eq!(door["address"], format!("127.0.0.1:{port}"));
    assert_eq!(door["listening"], false);
    assert!(
        door["reason"].as_str().unwrap().contains("in use"),
        "{door}"
    );
    // Calls reach the holder, not the daemon.
    let caller = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let (held, _) = holder.accept().unwrap();
    drop((caller, held));
    drop(holder);
    daemon.listening();
    assert_eq!(
        peer_list(&sb)["door"],
        json!({"address": format!("127.0.0.1:{port}"), "listening": true})
    );
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"]["agents"][0]["name"],
        "builder"
    );
    let log = log_of(daemon);
    let not_listening = format!("atmd: the peer door is not listening on 127.0.0.1:{port}: ");
    let listens = format!("atmd: the peer door listens on 127.0.0.1:{port}");
    let (before, after) = log.split_once(&listens).expect(&log);
    assert_eq!(before.matches(&not_listening).count(), 1, "{log}");
    assert!(!after.contains(&not_listening), "{log}");
}

#[test]
fn each_daemon_lists_the_others_agents_within_its_reach() {
    // `north` shows `south` everything; `south` shows `north` one agent.
    let pair = pair("\"all\"", "[\"planner\"]", NORTH_SOUTH);
    let _north = start(&pair.north, REFRESH);
    let _south = start(&pair.south, REFRESH);
    seated(&pair.north, "builder", "Builds the door");
    seated(&pair.north, "reviewer", "Reviews it");
    seated(&pair.south, "planner", "Plans the work");
    seated(&pair.south, "tester", "Tests it");
    listening(&pair.north);
    listening(&pair.south);

    let north_view = json!([{"id": "planner", "summary": "Plans the work"}]);
    wait_peer(&pair.north, "south", |peer| peer["agents"] == north_view);
    let south_view = json!([
        {"id": "builder", "summary": "Builds the door"},
        {"id": "reviewer", "summary": "Reviews it"},
    ]);
    wait_peer(&pair.south, "north", |peer| peer["agents"] == south_view);
    // The local list and status are what they were: no peer in them.
    let local = pair.north.call("list", json!({})).unwrap();
    assert_eq!(local["ids"], json!(["builder", "reviewer"]));
    assert!(!local.to_string().contains("planner"));
}

#[test]
fn the_kept_list_follows_peer_and_seat_changes_and_the_local_switch() {
    let pair = pair("[\"builder\"]", "\"all\"", NORTH_SOUTH);
    let hidden = Asker::start(&pair.north, "reviewer");
    let _north = start(&pair.north, REFRESH);
    launch(&pair.south, "planner", &[]);

    let down = wait_state(&pair.north, "south", "unreachable");
    hidden.assert_no_peer();
    // Still down, at a later time: unreachable since the first time, not since now.
    clock_passed(down["since"].as_u64().unwrap());
    assert_eq!(peer_state(&pair.north, "south"), down);

    let south = start(&pair.south, &[]);
    let planner = json!([{"id": "planner", "summary": ""}]);
    wait_peer(&pair.north, "south", |peer| peer["agents"] == planner);
    hidden.assert_no_peer();

    seated(&pair.south, "tester", "Tests the work");
    let both = json!([
        {"id": "planner", "summary": ""}, {"id": "tester", "summary": "Tests the work"},
    ]);
    wait_peer(&pair.north, "south", |peer| peer["agents"] == both);
    hidden.assert_no_peer();
    ok_atm(&pair.south, &["stop", "tester"]);
    wait_peer(&pair.north, "south", |peer| peer["agents"] == planner);
    hidden.assert_no_peer();

    ok_atm(&pair.north, &["peer", "off", "south"]);
    assert_eq!(
        peer_rows(&pair.north, 1),
        ["south: off (it was switched off by the owner)"]
    );
    hidden.assert_no_peer();
    ok_atm(&pair.north, &["peer", "on", "south"]);
    wait_peer(&pair.north, "south", |peer| peer["agents"] == planner);
    hidden.assert_no_peer();

    drop(south);
    let down_again = wait_state(&pair.north, "south", "unreachable");
    assert!(down_again["since"].as_u64() >= down["since"].as_u64());
}

#[test]
fn a_peer_that_did_not_answer_is_not_asked_again_for_the_interval() {
    let pair = pair("\"all\"", "\"all\"", NORTH_SOUTH);
    // The default test interval is an hour, so the test only sees the startup ask.
    let _north = start(&pair.north, &[]);
    launch(&pair.south, "planner", &[]);
    let down = wait_state(&pair.north, "south", "unreachable");

    // The peer is back and answers whoever asks it.
    let _south = start(&pair.south, &[]);
    listening(&pair.south);
    let south_port = peer_list(&pair.south)["door"]["address"]
        .as_str()
        .and_then(|address| address.rsplit(':').next())
        .and_then(|port| port.parse().ok())
        .unwrap();
    assert!(ask(south_port, "north", "south", NORTH_SOUTH, LIST).is_ok());
    // `north` remembers, and does not ask.
    assert_eq!(peer_state(&pair.north, "south"), down);
    ok_atm(&pair.north, &["peer", "off", "south"]);
    ok_atm(&pair.north, &["peer", "on", "south"]);
    assert_eq!(peer_rows(&pair.north, 0), ["south: no answer yet"]);
}

#[test]
fn a_wrong_key_on_one_side_is_refused_on_both_and_not_unreachable() {
    let pair = pair("\"all\"", "\"all\"", [9; 32]);
    let _north = start(&pair.north, REFRESH);
    let _south = start(&pair.south, REFRESH);
    launch(&pair.north, "builder", &[]);
    launch(&pair.south, "planner", &[]);
    listening(&pair.north);
    listening(&pair.south);
    for (sb, peer) in [(&pair.north, "south"), (&pair.south, "north")] {
        let state = wait_state(sb, peer, "refused");
        assert!(!state.to_string().contains("builder") && !state.to_string().contains("planner"));
    }
}

#[test]
fn a_peer_that_knows_this_install_by_another_name_or_address_refuses() {
    let (north, south) = (Sandbox::new(), Sandbox::new());
    let (north_reserved, south_reserved) = (ReservedPort::bind(), ReservedPort::bind());
    let (north_port, south_port) = (north_reserved.port(), south_reserved.port());
    federate(
        &north,
        "north",
        north_port,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    // `south` is paired with `nord`, not `north`.
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("nord", north_port, NORTH_SOUTH)],
    );
    let _north = start(&north, REFRESH);
    let south_daemon = start(&south, &[]);
    wait_state(&north, "south", "refused");

    // The right name, and an address `north` does not call from.
    drop(south_daemon);
    wait_state(&north, "south", "unreachable");
    federate(
        &south,
        "south",
        south_port,
        &[Peer::at("north", north_port, NORTH_SOUTH).address("127.0.0.9:7411")],
    );
    let _south = start(&south, &[]);
    wait_state(&north, "south", "refused");
}

#[test]
fn atm_list_does_not_wait_for_a_silent_peer() {
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", silent.local_addr().unwrap().port(), NORTH_SOUTH).reach("[]")],
    );
    let hidden = Asker::start(&sb, "reviewer");
    let _daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "3600000")]);
    readable(&silent, Instant::now() + WAIT);
    let (taken, _) = silent.accept().unwrap();
    taken.set_read_timeout(Some(WAIT)).unwrap();
    let mut hello = String::new();
    BufReader::new(&taken).read_line(&mut hello).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&hello).unwrap()["to"],
        "south"
    );
    // Keep the exchange open without answering. The command bound is only a hang guard.
    for _ in 0..3 {
        let rows = ok_atm(&sb, &["list"]);
        assert!(
            rows.lines().any(|row| row == "south: no answer yet"),
            "{rows}"
        );
    }
    let rows = ok_atm(&sb, &["list", "--json"]);
    assert!(
        rows.lines().any(|row| {
            serde_json::from_str::<Value>(row).unwrap()
                == json!({"peer": "south", "state": "asking"})
        }),
        "{rows}"
    );
    hidden.assert_no_peer();
    drop(taken);
}

#[test]
fn a_peer_that_accepts_and_says_nothing_is_refused_at_the_deadline() {
    // Not a daemon: a listener that takes the call and never answers.
    let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at(
            "south",
            silent.local_addr().unwrap().port(),
            NORTH_SOUTH,
        )],
    );
    // The listener never answers, and nothing has to happen inside this limit: the daemon gives up when it
    // has passed, whatever it had sent by then.
    let before = Instant::now();
    let _daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "2000")]);
    wait_state(&sb, "south", "refused");
    // Refused at the deadline, not before it.
    assert!(before.elapsed() >= Duration::from_millis(2000));
    // It was reached: there is a connection to take. The daemon has closed it, having sent its first line
    // if it got that far inside the limit, and nothing else.
    let (mut taken, _) = silent.accept().unwrap();
    taken.set_read_timeout(Some(WAIT)).unwrap();
    let mut sent = Vec::new();
    taken.read_to_end(&mut sent).unwrap();
    if !sent.is_empty() {
        assert_eq!(sent.iter().filter(|&&byte| byte == b'\n').count(), 1);
        let first: Value = serde_json::from_slice(&sent).unwrap();
        assert_eq!(
            (&first["from"], &first["to"]),
            (&json!("north"), &json!("south"))
        );
    }
}

#[test]
fn the_door_log_budget_is_separate_and_repeated_list_refusals_are_quiet() {
    let (release, ready) = std::sync::mpsc::channel();
    let (calls, asked) = std::sync::mpsc::channel();
    let first = std::cell::Cell::new(true);
    let south_port = answering_with(NORTH_SOUTH, move |_| {
        if first.replace(false) {
            ready.recv_timeout(WAIT).unwrap();
        }
        let _ = calls.send(());
        json!({"error":{"code":"unknown_method", "message":"no list"}})
    });
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        0,
        &[Peer::at("south", south_port, NORTH_SOUTH)],
    );
    let daemon = start(&sb, REFRESH);
    let port = daemon.listening_port();
    // The door is up once it answers; the local asker has a separate log budget.
    assert!(ask(port, "south", "north", NORTH_SOUTH, LIST).is_ok());
    // More calls from an address that is no peer's than the door logs in a minute, which any process on
    // this machine can make. Each is closed after its line is logged, or counted and left out.
    for _ in 0..8 {
        assert_eq!(Call::from(Ipv4Addr::new(127, 0, 0, 3), port).closed(), b"");
    }
    release.send(()).unwrap();
    let refused = wait_state(&sb, "south", "refused");
    let refusal_line = "atmd: peer 'south' was reached and gave no list: ";
    daemon.line(refusal_line);
    // The third call starts only after the second outcome has been kept and any log line written.
    for _ in 0..3 {
        asked.recv_timeout(WAIT).unwrap();
    }
    assert_eq!(peer_state(&sb, "south"), refused);
    let log = log_of(daemon);
    let closed = "atmd: the peer door closed a call from 127.0.0.3: ";
    let lines = |start: &str| log.lines().filter(|line| line.starts_with(start)).count();
    // The door's lines for this minute were used up (five, or more if a minute ended among the calls)...
    assert!((5..=8).contains(&lines(closed)), "{log}");
    // ...and the line about the peer is there all the same, once despite repeated refusals.
    assert_eq!(lines(refusal_line), 1, "{log}");
}

#[test]
fn with_no_federation_section_nothing_listens_or_changes_in_the_message_store() {
    let sb = Sandbox::new();
    launch(&sb, "builder", &[]);
    let _daemon = start(&sb, &[]);
    assert_eq!(peer_list(&sb), json!({"peers": []}));
    sb.call("send", json!({"to": "builder", "body": "local"}))
        .unwrap();
    assert!(!sb.paths.messages().join("store-id").exists());
    assert!(!sb.paths.root.join("peers").exists());
    let actual = fs::read_to_string(sb.paths.log()).unwrap();
    let message: Message = serde_json::from_str(&actual).unwrap();
    let from = serde_json::to_string(&message.from).unwrap();
    let at = message.at;
    let before_federation = format!(
        "{{\"id\":\"m1\",\"from\":{from},\"to\":\"builder\",\"body\":\"local\",\"reply_to\":null,\"blocker\":false,\"notice\":false,\"final_text\":false,\"at\":{at}}}\n"
    );
    assert_eq!(actual, before_federation);
}

/// Stops `daemon` and gives its log.
fn log_of(mut daemon: Atmd) -> String {
    daemon.process.child.kill().unwrap();
    daemon.process.child.wait().unwrap();
    daemon.wait_log("end of stderr", |log| log.closed)
}

#[test]
fn a_bad_section_turns_federation_off_and_the_daemon_runs_on() {
    let sb = Sandbox::new();
    let reserved = ReservedPort::bind();
    let port = reserved.port();
    fs::create_dir_all(&sb.paths.root).unwrap();
    fs::write(
        sb.paths.config(),
        format!("[federation]\nname = \"north\"\nlisten = \"127.0.0.1:{port}\"\nextra = 1\n"),
    )
    .unwrap();
    let builder = Asker::start(&sb, "builder");
    let daemon = start_unready(&sb, &[]);
    assert_eq!(
        sb.call("list", json!({})).unwrap()["ids"],
        json!(["builder"])
    );
    // The owner is told that it is off and what kind of mistake it is, in a text the daemon picked: what the
    // file holds is in the log.
    let why = "it has a line that is not a federation setting";
    assert_eq!(peer_list(&sb), json!({"off": why, "peers": []}));
    assert_eq!(peer_rows(&sb, 1), [format!("federation: off ({why})")]);
    // An agent is told nothing: its own row, and no other line on either stream.
    let seen = builder.ask();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["id"], "builder");
    // Nothing listens where the section said.
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
    let log = log_of(daemon);
    assert!(log.contains("atmd: federation is off: "), "{log}");
    assert!(log.contains("unknown field `extra`"), "{log}");
}

#[test]
fn a_peer_whose_key_file_is_missing_or_readable_by_others_is_off_and_the_rest_works() {
    let sb = Sandbox::new();
    let (east_port, west_port) = (ReservedPort::bind(), ReservedPort::bind());
    // Where the peer with no key file is said to be, something listens: it must not be called.
    let uncalled = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut missing = Peer::at("south", uncalled.local_addr().unwrap().port(), NORTH_SOUTH);
    missing.key = None;
    federate(
        &sb,
        "north",
        0,
        &[
            missing,
            Peer::at("east", east_port.port(), NORTH_EAST),
            Peer::at("west", west_port.port(), [3; 32]),
        ],
    );
    write_key(&sb, "east", &STANDARD.encode(NORTH_EAST), 0o644);
    launch(&sb, "builder", &[]);
    let daemon = start(&sb, &[]);
    let port = daemon.listening_port();
    listening(&sb);
    assert_eq!(
        sb.call("list", json!({})).unwrap()["ids"],
        json!(["builder"])
    );
    // The peer whose key could be used is the only one that is asked. The others are off, each with why,
    // and the why is a text the daemon picked: no path, nothing out of the file.
    wait_state(&sb, "west", "unreachable");
    let list = peer_list(&sb);
    let peers = list["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 3, "{list}");
    assert_eq!(peers[0]["name"], "west");
    assert_eq!(peers[0]["state"], "unreachable");
    let south = "its key file is missing";
    let east = "its key file has mode 0644; it must be 0600";
    assert_eq!(
        peers[1..],
        [
            json!({"name": "south", "state": "off", "reason": south}),
            json!({"name": "east", "state": "off", "reason": east}),
        ]
    );
    let rows = peer_rows(&sb, 1);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(
        rows[1..],
        [
            format!("south: off ({south})"),
            format!("east: off ({east})")
        ]
    );
    // A peer that is off is never called.
    uncalled.set_nonblocking(true).unwrap();
    let called = uncalled.accept().map(|_| ()).map_err(|e| e.kind());
    assert_eq!(called, Err(std::io::ErrorKind::WouldBlock));
    // And to the door it is nobody: the others' keys open nothing.
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap_err(),
        b""
    );
    assert_eq!(
        ask(port, "east", "north", NORTH_EAST, LIST).unwrap_err(),
        b""
    );
    assert!(ask(port, "west", "north", [3; 32], LIST).is_ok());
    let log = log_of(daemon);
    let said = |peer: &str, why: &str| {
        log.lines().any(|line| {
            line.starts_with(&format!(
                "atmd: federation: peer '{peer}' is off: its key file "
            )) && line.ends_with(why)
        })
    };
    assert!(said("south", "south.key is missing"), "{log}");
    assert!(
        said("east", "east.key has mode 0644; it must be 0600"),
        "{log}"
    );
    assert!(!log.contains(&STANDARD.encode(NORTH_EAST)), "{log}");
    let unchecked = "atmd: federation: peer 'west': login is not checked (no login configured)";
    assert_eq!(
        log.lines().filter(|line| *line == unchecked).count(),
        1,
        "{log}"
    );
}

/// The lines `atm list` prints for `sb`'s owner.
fn atm_list(sb: &Sandbox, args: &[&str]) -> Vec<String> {
    let out = sb.atm(&[&["list"], args].concat());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The lines of `atm list` that are about paired daemons: the ones after the `own` rows of this daemon.
fn peer_rows(sb: &Sandbox, own: usize) -> Vec<String> {
    let lines = atm_list(sb, &[]);
    assert!(lines.len() >= own, "{lines:?}");
    lines[own..].to_vec()
}

#[test]
fn atm_list_shows_the_other_daemons_agents_as_name_at_peer() {
    // `north` shows `south` everything; `south` shows `north` one agent.
    let pair = pair("\"all\"", "[\"planner\"]", NORTH_SOUTH);
    let _north = start(&pair.north, REFRESH);
    let _south = start(&pair.south, REFRESH);
    seated(&pair.north, "builder", "Builds the door");
    seated(&pair.north, "reviewer", "Reviews it");
    seated(&pair.south, "planner", "Plans the work");
    seated(&pair.south, "tester", "Tests it");
    listening(&pair.north);
    listening(&pair.south);
    wait_peer(&pair.north, "south", |peer| {
        peer["agents"][0]["id"] == "planner"
    });
    wait_peer(&pair.south, "north", |peer| {
        peer["agents"].as_array().is_some_and(|a| a.len() == 2)
    });

    // After its own two rows, exactly the one agent `south` lets it reach.
    let north = atm_list(&pair.north, &[]);
    assert_eq!(north.len(), 3, "{north:?}");
    assert!(north[0].starts_with("builder ") && north[1].starts_with("reviewer "));
    assert_eq!(north[2], "planner@south  running  Plans the work");

    let south = atm_list(&pair.south, &[]);
    assert_eq!(south.len(), 4, "{south:?}");
    assert!(south[0].starts_with("planner ") && south[1].starts_with("tester "));
    assert_eq!(
        south[2..],
        [
            "builder@north   running  Builds the door",
            "reviewer@north  running  Reviews it"
        ]
    );

    // With --json: a line per remote agent, with the peer it is of.
    let json: Vec<Value> = atm_list(&pair.north, &["--json"])
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(json.len(), 3);
    assert!(json[0].get("peer").is_none() && json[1].get("peer").is_none());
    assert_eq!(
        json[2],
        json!({"peer": "south", "id": "planner", "running": true, "summary": "Plans the work"})
    );
}

#[test]
fn atm_list_says_unreachable_for_a_stopped_peer_and_refused_for_a_wrong_key() {
    let stopped = pair("\"all\"", "\"all\"", NORTH_SOUTH);
    let _north = start(&stopped.north, REFRESH);
    launch(&stopped.north, "builder", &[]);
    wait_state(&stopped.north, "south", "unreachable");
    let rows = peer_rows(&stopped.north, 1);
    let [row] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    let time = row
        .strip_prefix("south: unreachable since ")
        .unwrap_or_else(|| panic!("{row}"));
    let clock: Vec<&str> = time.split(':').collect();
    assert!(
        clock.len() == 2
            && clock
                .iter()
                .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit())),
        "{row}"
    );
    let json: Vec<Value> = atm_list(&stopped.north, &["--json"])
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(json[1]["peer"], "south");
    assert_eq!(json[1]["state"], "unreachable");
    assert!(json[1]["since"].is_u64());

    // The peer is back: the list shows its agents again after a refresh.
    let _south = start(&stopped.south, &[]);
    seated(&stopped.south, "planner", "Plans the work");
    wait_peer(&stopped.north, "south", |peer| {
        peer["agents"][0]["id"] == "planner"
    });
    assert_eq!(
        peer_rows(&stopped.north, 1),
        ["planner@south  running  Plans the work"]
    );

    let wrong = pair("\"all\"", "\"all\"", [9; 32]);
    let _north = start(&wrong.north, REFRESH);
    let _south = start(&wrong.south, REFRESH);
    launch(&wrong.south, "planner", &[]);
    wait_state(&wrong.north, "south", "refused");
    wait_state(&wrong.south, "north", "refused");
    assert_eq!(
        peer_rows(&wrong.north, 0),
        ["south: refused (check the key, the names and the address on both sides)"]
    );
    assert_eq!(
        peer_rows(&wrong.south, 1),
        ["north: refused (check the key, the names and the address on both sides)"]
    );
}

#[test]
fn atm_list_says_that_the_door_is_not_listening_until_its_port_is_free() {
    let reserved = ReservedPort::bind();
    let port = reserved.port();
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    let sb = Sandbox::new();
    federate(&sb, "north", port, &[]);
    launch(&sb, "builder", &[]);
    let daemon = start_unready(&sb, &[]);
    let rows = peer_rows(&sb, 1);
    let [row] = rows.as_slice() else {
        panic!("{rows:?}");
    };
    let said = format!("the peer door is not listening on 127.0.0.1:{port}: ");
    assert!(row.starts_with(&said) && row.contains("in use"), "{row}");
    drop(holder);
    daemon.listening();
    assert_eq!(peer_rows(&sb, 1), [""; 0]);
}

/// Starts the agent `id` of `sb` as this shell script, with `atm` reaching `sb`'s daemon from below its
/// launcher. The caller owns the returned run and publishes its record.
fn launch_script(sb: &Sandbox, id: &str, script: &str, args: &[&Path]) -> Record {
    fs::create_dir_all(sb.paths.agent(&agent_id(id))).unwrap();
    let mut argv = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        id.to_owned(),
    ];
    argv.extend(args.iter().map(|arg| arg.display().to_string()));
    let spec = Spec {
        dir: sb.dir.path().to_path_buf(),
        argv,
        atm_core_home: None,
        input: sb.paths.input(&agent_id(id)),
        output: sb.paths.output(&agent_id(id)),
        grace_ms: 300,
        replacement: None,
        fds: Vec::new(),
        watch_locks: Vec::new(),
        bwrap_mount_sync: false,
        lock_kill_report: None,
        lock_watch_markers: None,
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_atm-launcher"))
        .env("ATM_CORE_HOME", &sb.paths.root)
        // `Sandbox` kills on drop only what carries this.
        .env("FAKE_LOG", &sb.log)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let json = serde_json::to_vec(&spec).unwrap();
    child.stdin.take().unwrap().write_all(&json).unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    child.wait().unwrap();
    let Ok(Report::Started { launcher, agent }) = serde_json::from_str(&line) else {
        panic!("launch of {id} failed: {line}");
    };
    Record {
        id: id.parse().unwrap(),
        harness: "claude".to_owned(),
        model: None,
        effort: None,
        dir: spec.dir,
        wrapper: Vec::new(),
        args: Vec::new(),
        launcher,
        agent,
        input: spec.input,
        output: spec.output,
        manage: false,
        sandbox: Default::default(),
        unboxed: false,
        grants: Default::default(),
        seat: None,
        started_by: None,
        skills: Vec::new(),
        mcps: Vec::new(),
    }
}

/// Not a daemon: a listener that holds `key` as `south` and seals `answer` to every `list` from `north`.
fn answering(key: [u8; 32], answer: Value) -> u16 {
    answering_with(key, move |request| {
        assert_eq!(request, json!({"method": "list", "params": {}}));
        answer.clone()
    })
}

fn answering_with(key: [u8; 32], answer: impl Fn(Value) -> Value + Send + 'static) -> u16 {
    answering_as("south", key, answer)
}

fn answering_as(
    name: &'static str,
    key: [u8; 32],
    answer: impl Fn(Value) -> Value + Send + 'static,
) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    answer_on_as(listener, name, key, answer);
    port
}

fn answer_on(
    listener: TcpListener,
    key: [u8; 32],
    answer: impl Fn(Value) -> Value + Send + 'static,
) {
    answer_on_as(listener, "south", key, answer);
}

fn answer_on_as(
    listener: TcpListener,
    name: &'static str,
    key: [u8; 32],
    answer: impl Fn(Value) -> Value + Send + 'static,
) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = || {
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).unwrap();
                assert_eq!(line.pop(), Some(b'\n'));
                line
            };
            let hello = Hello::read(&line()).unwrap();
            let (second, keys) = hello.answer(&PairKey::new(key), "north", name).unwrap();
            stream
                .write_all(&[second.as_slice(), b"\n"].concat())
                .unwrap();
            let (request, sealer) = keys.open(&line()).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            let reply = serde_json::to_vec(&answer(request)).unwrap();
            let fourth = sealer.seal(&reply).unwrap();
            stream
                .write_all(&[fourth.as_slice(), b"\n"].concat())
                .unwrap();
        }
    });
}

#[test]
fn an_internal_error_holds_the_whole_peer_queue_and_is_shown_in_status() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let recovered = Arc::new(AtomicBool::new(false));
    let ready = Arc::clone(&recovered);
    let (sent, attempted) = std::sync::mpsc::channel();
    let port = answering_with(NORTH_SOUTH, move |request| {
        if request["method"] == "list" {
            return json!({"result": {"agents": []}});
        }
        assert_eq!(request["method"], "deliver");
        sent.send(request["params"]["number"].as_u64().unwrap())
            .unwrap();
        if ready.load(Ordering::Relaxed) {
            json!({"result": {"taken": "stored"}})
        } else {
            json!({"error": {"code": "internal", "message": "peer diagnostic, not for the owner"}})
        }
    });
    let sb = Sandbox::scripted();
    federate(&sb, "north", 0, &[Peer::at("south", port, NORTH_SOUTH)]);
    launch_scripted(&sb, "builder", "claude");
    let daemon = start(&sb, &[]);
    let mut status =
        client::open(&sb.paths.socket(), "status", json!({"follow":true}), WAIT).unwrap();
    assert!(status
        .next(Some(WAIT))
        .unwrap()
        .unwrap()
        .get("peer_holds")
        .is_none());
    ok_atm(&sb, &["send", "reviewer@south", "first"]);
    wait_held(&daemon, &sb, "south", "at_peer");
    assert_eq!(
        status.next(Some(WAIT)).unwrap().unwrap()["peer_holds"]["south"],
        json!({"kind":"at_peer"})
    );
    let shown = ok_atm(&sb, &["status"]);
    assert!(
        shown.contains("south: delivery held at the peer"),
        "{shown}"
    );
    assert!(
        !shown.contains("unreachable") && !shown.contains("peer diagnostic"),
        "{shown}"
    );

    let sent = ok_atm(&sb, &["send", "other@south", "second"]);
    assert_eq!(
        sent,
        "m2 queued for other@south: delivery to south is held at the peer\n"
    );
    assert_eq!(
        peer_rows(&sb, 1),
        ["south: 2 messages waiting: delivery is held at the peer"]
    );
    assert_eq!(attempted.recv_timeout(WAIT).unwrap(), 1);
    assert!(matches!(
        attempted.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    ok_atm(
        &sb,
        &[
            "send",
            "builder",
            "--blocker",
            "run $ATM status --json ; say checked",
        ],
    );
    let ran = sb.logged("ran");
    let own: Value = serde_json::from_str(ran[0].split_once(" -> 0: ").unwrap().1).unwrap();
    assert!(
        !own["agents"].is_null() && own.get("peer_holds").is_none(),
        "{own}"
    );
    assert_eq!(
        sb.call("status", json!({})).unwrap()["peer_holds"]["south"]["kind"],
        "at_peer"
    );

    recovered.store(true, Ordering::Relaxed);
    south_lists_north(&sb);
    assert_eq!(attempted.recv_timeout(WAIT).unwrap(), 1);
    assert_eq!(attempted.recv_timeout(WAIT).unwrap(), 2);
    // Reading the agent's status may have produced intervening local work updates.
    while status
        .next(Some(WAIT))
        .unwrap()
        .unwrap()
        .get("peer_holds")
        .is_some()
    {}
}

#[test]
fn a_caller_check_failure_does_not_clear_uncertainty_from_an_unknown_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let deliveries = AtomicUsize::new(0);
    let port = answering_with(NORTH_SOUTH, move |request| {
        if request["method"] == "list" {
            return json!({"result": {"agents": []}});
        }
        assert_eq!(request["method"], "deliver");
        let (code, message) = match deliveries.fetch_add(1, Ordering::Relaxed) {
            // Simulate a wire code from a newer receiver that this sender does not know.
            0 => ("unknown_future_error", "first attempt failed"),
            1 => ("caller_check_failed", "caller check failed"),
            _ => ("off", "link off"),
        };
        json!({"error": {"code": code, "message": message}})
    });
    let sb = north_of(port);
    let daemon = start(&sb, &[]);
    let mut history = follow(&sb);
    ok_atm(&sb, &["send", "reviewer@south", "possibly stored"]);
    wait_held(&daemon, &sb, "south", "at_peer");
    south_lists_north(&sb);
    daemon.line("atmd: peer 'south' gave a delivery error: caller check failed");
    south_lists_north(&sb);
    let notice = next_matching(&mut history, |m| m.notice);
    assert_eq!(
        notice.body,
        "south has switched this link off; delivery is uncertain"
    );
}

#[test]
fn authenticated_malformed_replies_hold_delivery_at_the_peer() {
    for reply in [
        json!({"result": {"taken": "queued"}}),
        json!({"unexpected": true}),
    ] {
        let port = answering_with(NORTH_SOUTH, move |request| {
            if request["method"] == "list" {
                json!({"result": {"agents": []}})
            } else {
                assert_eq!(request["method"], "deliver");
                reply.clone()
            }
        });
        let sb = north_of(port);
        let daemon = start(&sb, &[]);
        ok_atm(&sb, &["send", "reviewer@south", "queued"]);
        wait_held(&daemon, &sb, "south", "at_peer");
        assert_eq!(
            sb.call("status", json!({})).unwrap()["peer_holds"]["south"],
            json!({"kind":"at_peer"})
        );
    }
}

#[test]
fn an_old_peer_holds_the_head_and_the_retry_accepts_result_extensions() {
    let ready = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let now = std::sync::Arc::clone(&ready);
    let (sent, attempts) = std::sync::mpsc::channel();
    let port = answering_with(NORTH_SOUTH, move |request| {
        if request["method"] == "list" {
            return json!({"result": {"agents": []}});
        }
        assert_eq!(request["method"], "deliver");
        let _ = sent.send(request["params"]["number"].as_u64().unwrap());
        if now.load(std::sync::atomic::Ordering::Relaxed) {
            json!({"result": {"taken": "stored", "more": true}})
        } else {
            json!({"error": {"code": "unknown_method", "message": "untrusted"}})
        }
    });
    let sb = north_of(port);
    let daemon = start(&sb, &[]);
    ok_atm(&sb, &["send", "reviewer@south", "first"]);
    wait_held(&daemon, &sb, "south", "unsupported");
    ok_atm(&sb, &["send", "reviewer@south", "second"]);
    assert_eq!(
        peer_rows(&sb, 0),
        ["south: 2 messages waiting: it runs an atm that does not take messages yet"]
    );
    assert_eq!(attempts.recv_timeout(WAIT).unwrap(), 1);
    ready.store(true, std::sync::atomic::Ordering::Relaxed);
    south_lists_north(&sb);
    assert_eq!(attempts.recv_timeout(WAIT).unwrap(), 1);
    assert_eq!(attempts.recv_timeout(WAIT).unwrap(), 2);
}

/// `north`, paired with whatever listens on `port` as `south`.
fn north_of(port: u16) -> Sandbox {
    let sb = Sandbox::new();
    federate(&sb, "north", 0, &[Peer::at("south", port, NORTH_SOUTH)]);
    sb
}

#[test]
fn a_summary_from_a_peer_stays_one_row_whatever_it_carries() {
    // The key opens, and what comes back is still another machine's: a newline with a row made up after
    // it, and an escape sequence.
    let summary = "Plans\nroot@south  running  Owns it all\u{1b}[2J";
    let port = answering(
        NORTH_SOUTH,
        json!({"result": {"agents": [{"name": "planner", "summary": summary, "extra": 1}], "extra": 2}}),
    );
    let sb = north_of(port);
    let _daemon = start(&sb, &[]);
    // Made one line in the daemon, before any local caller has it.
    let shown = "Plans\\nroot@south  running  Owns it all\\u{1b}[2J";
    assert_eq!(
        wait_state(&sb, "south", "answered")["agents"],
        json!([{"id": "planner", "summary": shown}])
    );
    // Through a pipe, as an agent reads it: one row.
    assert_eq!(
        peer_rows(&sb, 0),
        [format!("planner@south  running  {shown}")]
    );
    let json = atm_list(&sb, &["--json"]);
    let [line] = json.as_slice() else {
        panic!("{json:?}");
    };
    assert_eq!(
        serde_json::from_str::<Value>(line).unwrap(),
        json!({"peer": "south", "id": "planner", "running": true, "summary": shown})
    );
}

#[test]
fn a_reply_that_opens_and_names_what_is_not_an_agent_counts_as_refused() {
    for name in ["x@y", "planner\nroot", ""] {
        let port = answering(
            NORTH_SOUTH,
            json!({"result": {"agents": [
                {"name": "planner", "summary": "Plans the work"},
                {"name": name, "summary": ""},
            ]}}),
        );
        let sb = north_of(port);
        let _daemon = start(&sb, &[]);
        wait_state(&sb, "south", "refused");
        assert_eq!(
            peer_rows(&sb, 0),
            ["south: refused (check the key, the names and the address on both sides)"],
            "{name:?}"
        );
    }
}

#[test]
fn a_peer_that_does_not_understand_list_is_not_a_key_error() {
    let port = answering_with(NORTH_SOUTH, |request| {
        // A delivery can reach the keyed listener before the list. Keep serving either order.
        match request["method"].as_str() {
            Some("list") => {
                assert_eq!(request["params"], json!({}));
                json!({"error": {"code": "unknown_method", "message": "not text we show"}})
            }
            Some("deliver") => json!({"result": {"taken": "stored"}}),
            _ => panic!("unexpected peer request: {request}"),
        }
    });
    let sb = north_of(port);
    let _daemon = start(&sb, &[]);
    wait_state(&sb, "south", "refused");
    assert_eq!(
        peer_rows(&sb, 0),
        ["south: refused (it does not understand the peer list request)"]
    );
}

/// An agent that, once the test opens its gate, runs `atm list --json` as itself and leaves what it printed.
struct Asker {
    gate: fs::File,
    answer: PathBuf,
    run: Option<Record>,
}

impl Asker {
    fn start(sb: &Sandbox, id: &str) -> Self {
        let gate = sb.dir.path().join(format!("{id}.gate"));
        let answer = sb.dir.path().join(format!("{id}.answer"));
        let path = std::ffi::CString::new(gate.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid C string that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        // Use a shell builtin: a forked FIFO reader can outlive the agent that was waiting on it.
        let script = r#"echo "pid: $$" >> "$FAKE_LOG"
while IFS= read -r request < "$1" && [ "$request" = ask ]; do
    timeout "$4" "$2" list --json > "$3.part" 2>&1
    echo "exit: $?" >> "$3.part"
    mv "$3.part" "$3"
done"#;
        let atm = Path::new(env!("CARGO_BIN_EXE_atm"));
        let limit = WAIT.as_secs().to_string();
        let mut asker = Self {
            gate: fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&gate)
                .unwrap(),
            answer,
            run: None,
        };
        let run = asker.run.insert(launch_script(
            sb,
            id,
            script,
            &[&gate, atm, &asker.answer, Path::new(&limit)],
        ));
        Registry::new(sb.paths.clone()).put(run).unwrap();
        asker
    }

    /// Asks at the gate and gives what the agent's `atm list --json` printed, on both streams.
    fn said(&self) -> String {
        (&self.gate).write_all(b"ask\n").unwrap();
        wait_file(&self.answer);
        let text = fs::read_to_string(&self.answer).unwrap();
        fs::remove_file(&self.answer).unwrap();
        let (lines, exit) = text.trim_end().rsplit_once("exit: ").expect(&text);
        assert_eq!(exit, "0", "{text}");
        lines.to_owned()
    }

    /// The same, when every line of it is a JSON line: the rows, and nothing said beside them.
    fn ask(&self) -> Vec<Value> {
        let text = self.said();
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|_| panic!("{text}")))
            .collect()
    }

    fn assert_no_peer(&self) {
        let seen = self.ask();
        assert!(
            !seen.is_empty() && seen.iter().all(|line| line.get("peer").is_none()),
            "{seen:?}"
        );
    }
}

impl Drop for Asker {
    fn drop(&mut self) {
        // Keep the FIFO open on both ends through shutdown, so the stop survives even if
        // the shell is still running its last command or hasn't reached its first read.
        let _ = self.gate.write_all(b"stop\n");
        if let Some(run) = &self.run {
            let launcher = Held::open(run.launcher).ok().flatten();
            if !launcher.as_ref().is_some_and(|held| {
                held.exited(Duration::from_mins(2))
                    .is_ok_and(|exited| exited)
            }) {
                // Don't leave the fixture's tree behind on failure, even if it never reads stop.
                let _ = procid::kill_session(run.launcher, run.agent);
            }
        }
    }
}

#[test]
fn an_agent_sees_a_peers_rows_only_if_that_peers_reach_line_names_it() {
    // `south` may reach `builder` on `north`, and nobody else there.
    let pair = pair("[\"builder\"]", "\"all\"", NORTH_SOUTH);
    let _south = start(&pair.south, &[]);
    seated(&pair.south, "planner", "Plans the work");
    let builder = Asker::start(&pair.north, "builder");
    let reviewer = Asker::start(&pair.north, "reviewer");
    let _north = start(&pair.north, &[]);
    listening(&pair.north);
    wait_state(&pair.north, "south", "answered");

    let remote =
        json!({"peer": "south", "id": "planner", "running": true, "summary": "Plans the work"});
    let of_peers = |lines: Vec<Value>| -> Vec<Value> {
        lines
            .into_iter()
            .filter(|line| line.get("peer").is_some())
            .collect()
    };
    // The owner sees every peer.
    let owner: Vec<Value> = atm_list(&pair.north, &["--json"])
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(owner.len(), 3, "{owner:?}");
    assert_eq!(of_peers(owner), std::slice::from_ref(&remote));
    // The agent the reach line names sees the peer; both agents see the local two.
    let seen = builder.ask();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(of_peers(seen), std::slice::from_ref(&remote));
    // The agent outside it gets no row and no line for that peer.
    let seen = reviewer.ask();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(of_peers(seen), [json!(null); 0]);
}

#[test]
fn the_door_is_told_to_the_owner_and_to_no_agent() {
    // The door cannot have its address for as long as the test runs, which `atm list` says in a line with
    // that address. `south` may reach `builder` here, and nobody else.
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let south_port = ReservedPort::bind();
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        port,
        &[Peer::at("south", south_port.port(), NORTH_SOUTH).reach("[\"builder\"]")],
    );
    let builder = Asker::start(&sb, "builder");
    let reviewer = Asker::start(&sb, "reviewer");
    let _daemon = start_unready(&sb, &[]);
    let door = format!("the peer door is not listening on 127.0.0.1:{port}: ");

    // The owner is told.
    let owner = sb.atm(&["list", "--json"]);
    let said = String::from_utf8_lossy(&owner.stderr);
    assert!(
        said.lines().any(|line| line.starts_with(&door)),
        "{owner:?}"
    );
    // The agent a reach line names sees that peer, and nothing of the door: every line on either stream is
    // a JSON row, the local two and the peer's, and none holds the door's address.
    wait_state(&sb, "south", "unreachable");
    let seen = builder.ask();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2]["peer"], "south", "{seen:?}");
    assert_eq!(seen[2]["state"], "unreachable", "{seen:?}");
    let address = format!("127.0.0.1:{port}");
    assert!(
        seen.iter().all(|line| !line.to_string().contains(&address)),
        "{seen:?}"
    );
    // The agent no reach line names gets what it would with no federation: the two local rows as JSON,
    // and no other line on either stream.
    let seen = reviewer.ask();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen.iter().all(|line| line.get("peer").is_none()),
        "{seen:?}"
    );
}

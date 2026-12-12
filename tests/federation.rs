//! Federation step 1: the peer door and the merged list. Private daemons on loopback ports the test picks;
//! never a live atm, never another machine.

#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;

use atmd::daemon::peer::handshake::{Calling, PairKey};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant};
use support::{launch, Atmd, Sandbox};

/// How long a test waits for something that must happen. Generous: it is a bound, never a measure.
const WAIT: Duration = Duration::from_secs(30);

const NORTH_SOUTH: [u8; 32] = [1; 32];
const NORTH_EAST: [u8; 32] = [2; 32];

/// A loopback port nothing listens on now.
fn free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap().port()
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

/// Starts `sb`'s daemon with a door that retries its address at once.
fn start(sb: &Sandbox, env: &[(&str, &str)]) -> Atmd {
    let mut all = vec![("ATM_CORE_PEER_BIND_AGAIN_MS", "20")];
    all.extend_from_slice(env);
    sb.atmd(&all)
}

/// One raw connection to a door: what the test sends, and every byte the listener wrote.
struct Call {
    stream: TcpStream,
    received: Vec<u8>,
}

impl Call {
    /// Connects, once the door listens.
    fn to(port: u16) -> Self {
        let deadline = Instant::now() + WAIT;
        let stream = loop {
            match TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(Instant::now() < deadline, "no door on {port}: {error}");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        };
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
    let mut call = Call::to(port);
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

/// `north`, with the agent `builder` running, paired with `south` and `east`.
fn north(port: u16) -> Sandbox {
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        port,
        &[
            Peer::at("south", free_port(), NORTH_SOUTH),
            // `east` calls from an address no test calls from.
            Peer::at("east", 1, NORTH_EAST).address("127.0.0.9:7413"),
        ],
    );
    launch(&sb, "builder", &[]);
    sb
}

fn first_line(from: &str, to: &str) -> String {
    json!({"v": 1, "from": from, "to": to, "nc": STANDARD.encode([7; 32])}).to_string()
}

#[test]
fn the_right_key_and_names_get_the_list() {
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap(),
        json!({"result": {"agents": [{"id": "builder", "summary": ""}]}})
    );
}

#[test]
fn a_wrong_key_is_closed_after_the_nonce() {
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
    // Another pair's key, and a key of nobody.
    for key in [NORTH_EAST, [9; 32]] {
        let received = ask(port, "south", "north", key, LIST).unwrap_err();
        assert_only_a_nonce(&received, "wrong key");
    }
}

#[test]
fn a_request_box_that_does_not_open_is_closed_after_the_nonce() {
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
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
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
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
fn a_call_from_an_address_that_is_no_peers_is_closed_before_a_byte_is_read() {
    let port = free_port();
    let sb = Sandbox::new();
    // The only peer calls from an address this test does not call from.
    federate(
        &sb,
        "north",
        port,
        &[Peer::at("south", 1, NORTH_SOUTH).address("127.0.0.9:7412")],
    );
    launch(&sb, "builder", &[]);
    // An exchange may take ten minutes here: the close below is not the deadline's.
    let _daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "600000")]);
    // Nothing is sent: a listener that waited for the first line would still be waiting.
    assert_eq!(Call::to(port).closed(), b"");
    // And with everything else right.
    let received = ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap_err();
    assert_eq!(received, b"");
}

#[test]
fn an_unknown_field_in_a_line_is_closed_with_nothing_more_written() {
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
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
    let port = free_port();
    let sb = north(port);
    // An exchange may take ten minutes here: the close below is the limit's, not the deadline's.
    let _daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "600000")]);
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
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[("ATM_CORE_PEER_EXCHANGE_MS", "300")]);
    let mut call = Call::to(port);
    let sent = Instant::now();
    call.send(first_line("south", "north").as_bytes());
    // Nothing more is sent. The listener closes by itself, and not before its deadline.
    assert_only_a_nonce(&call.closed(), "silence after the first line");
    assert!(sent.elapsed() >= Duration::from_millis(300));

    // A caller that sends nothing at all is closed too, with nothing written.
    assert_eq!(Call::to(port).closed(), b"");
}

/// The method names of the local table, read from the daemon's own dispatch.
fn local_methods() -> Vec<String> {
    let source = include_str!("../crates/atmd/src/daemon/mod.rs");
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
    let port = free_port();
    let sb = north(port);
    let _daemon = start(&sb, &[]);
    let methods = local_methods();
    for known in [
        "start", "stop", "send", "send.as", "history", "status", "seat.new",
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
            // The one request the door has, and only without parameters.
            assert_eq!(answer["result"]["agents"][0]["id"], "builder");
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
        json!({"result": {"agents": [{"id": "builder", "summary": ""}]}})
    );
}

#[test]
fn a_peer_sees_only_the_agents_its_reach_line_names() {
    let port = free_port();
    let sb = Sandbox::new();
    federate(
        &sb,
        "north",
        port,
        &[
            Peer::at("south", free_port(), NORTH_SOUTH).reach("[\"builder\"]"),
            Peer::at("east", free_port(), NORTH_EAST).reach("[]"),
        ],
    );
    launch(&sb, "builder", &[]);
    launch(&sb, "reviewer", &[]);
    let _daemon = start(&sb, &[]);
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap(),
        json!({"result": {"agents": [{"id": "builder", "summary": ""}]}})
    );
    assert_eq!(
        ask(port, "east", "north", NORTH_EAST, LIST).unwrap(),
        json!({"result": {"agents": []}})
    );
}

#[test]
fn a_door_whose_port_is_taken_starts_listening_once_the_port_is_free() {
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let sb = north(port);
    let mut daemon = start(&sb, &[]);
    // The daemon is up and answers locally while another process has its door's port.
    assert!(sb.atm(&["list"]).status.success());
    // Calls reach the holder, not the daemon.
    let caller = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    let (held, _) = holder.accept().unwrap();
    drop((caller, held));
    drop(holder);
    assert_eq!(
        ask(port, "south", "north", NORTH_SOUTH, LIST).unwrap()["result"]["agents"][0]["id"],
        "builder"
    );
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let log = daemon.stderr();
    let not_listening = format!("atmd: the peer door is not listening on 127.0.0.1:{port}: ");
    let listens = format!("atmd: the peer door listens on 127.0.0.1:{port}");
    let (before, after) = log.split_once(&listens).expect(&log);
    assert_eq!(before.matches(&not_listening).count(), 1, "{log}");
    assert!(!after.contains(&not_listening), "{log}");
}

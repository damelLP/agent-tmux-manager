//! Request policy and streaming on actual loopback connections; no live ATM is involved.

use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    net::{Shutdown, TcpStream},
    os::unix::net::UnixListener,
    sync::{mpsc, Arc},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tiny_http::Server;

struct Http {
    server: Server,
    app: Arc<App>,
    port: u16,
    request_slots: transport::Slots,
    _dir: tempfile::TempDir,
}

impl Http {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Server::from_listener(listener, None).unwrap();
        let config: Config = toml::from_str(
            "port = 0\npublic_url = 'https://desk.example.test'\nlogin = 'person@example.test'",
        )
        .unwrap();
        let app = Arc::new(App {
            policy: config.policy(port).unwrap(),
            state: dir.path().to_owned(),
            daemon: Daemon {
                socket: dir.path().join("daemon.sock"),
                uploads: dir.path().to_owned(),
            },
            pairing: pairing::Pairing::open(dir.path().to_owned()).unwrap(),
            pair_gate: Mutex::new(()),
            stream_slots: transport::Slots::streams(),
            send_slots: transport::Slots::sends(),
        });
        Self {
            server,
            app,
            port,
            request_slots: transport::Slots::requests(),
            _dir: dir,
        }
    }

    fn send(&self, method: &str, path: &str, host: &str, headers: &str, body: &str) -> TcpStream {
        self.start(method, path, host, headers, body.len(), body)
    }

    fn start(
        &self,
        method: &str,
        path: &str,
        host: &str,
        headers: &str,
        length: usize,
        body: &str,
    ) -> TcpStream {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {length}\r\n{headers}\r\n{body}").unwrap();
        let request = self
            .server
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let app = Arc::clone(&self.app);
        let slot = self.request_slots.take().unwrap();
        thread::spawn(move || app.handle(request, slot));
        stream
    }

    fn raw(&self, method: &str, path: &str, host: &str, headers: &str, body: &str) -> String {
        let mut stream = self.send(method, path, host, headers, body);
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    }

    fn pair(&self) -> String {
        let code = self.app.pairing.issue().unwrap();
        let reply = self.raw(
            "POST",
            "/api/pair",
            HOST,
            &format!("{POST}Content-Type: application/json\r\n"),
            &json!({"code": code}).to_string(),
        );
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        let cookie = reply
            .lines()
            .find_map(|line| line.strip_prefix("Set-Cookie: "))
            .unwrap();
        for flag in ["Secure", "HttpOnly", "SameSite=Strict", "Max-Age="] {
            assert!(cookie.contains(flag), "{cookie}");
        }
        cookie.split(';').next().unwrap().to_owned()
    }
}

const HOST: &str = "desk.example.test";
const LOGIN: &str = "Tailscale-User-Login: person@example.test\r\n";
const POST: &str =
    "Tailscale-User-Login: person@example.test\r\nOrigin: https://desk.example.test\r\n";

#[test]
fn http_refuses_foreign_host_origin_and_missing_or_different_login() {
    let h = Http::new();
    for (host, headers) in [
        ("foreign.example.test", LOGIN),
        (
            HOST,
            "Tailscale-User-Login: person@example.test\r\nOrigin: https://foreign.example.test\r\n",
        ),
        (HOST, ""),
        (HOST, "Tailscale-User-Login: someone@example.test\r\n"),
    ] {
        assert!(h
            .raw("GET", "/", host, headers, "")
            .starts_with("HTTP/1.1 403"));
    }
    let ok = h.raw("GET", "/", HOST, LOGIN, "");
    assert!(ok.starts_with("HTTP/1.1 200"));
    assert!(ok.contains("script-src 'self'"));
    assert!(!ok.contains("'unsafe-inline'"));
    assert!(ok.contains("Referrer-Policy: no-referrer"));
    let local = format!("127.0.0.1:{}", h.port);
    assert!(h
        .raw("GET", "/", &local, LOGIN, "")
        .starts_with("HTTP/1.1 200"));
}

#[test]
fn only_versioned_katex_assets_are_cacheable() {
    let h = Http::new();
    for (file, mime, magic) in [
        (
            "katex.min.js",
            "text/javascript; charset=utf-8",
            b"".as_slice(),
        ),
        ("katex.min.css", "text/css; charset=utf-8", b"@font-face"),
        ("fonts/KaTeX_Main-Regular.woff2", "font/woff2", b"wOF2"),
    ] {
        let path = format!("/katex-0.19.1/{file}");
        let mut stream = h.send("GET", &path, HOST, LOGIN, "");
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        let end = reply.windows(4).position(|a| a == b"\r\n\r\n").unwrap();
        let headers = std::str::from_utf8(&reply[..end]).unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"), "{headers}");
        assert!(
            headers.contains(&format!("Content-Type: {mime}")),
            "{headers}"
        );
        assert!(headers.contains("Cache-Control: public, max-age=31536000, immutable"));
        assert!(headers.contains("X-Content-Type-Options: nosniff"));
        assert!(headers.contains("font-src 'self'"));
        assert!(!headers.contains("'unsafe-inline'") && !headers.contains("no-store"));
        assert!(!reply[end + 4..].is_empty() && reply[end + 4..].starts_with(magic));
    }
    for (method, path, login, status) in [
        ("GET", "/", LOGIN, "200"),
        ("GET", "/app.js", LOGIN, "200"),
        ("GET", "/app.css", LOGIN, "200"),
        ("GET", "/math.js", LOGIN, "200"),
        ("GET", "/api/session", LOGIN, "200"),
        ("GET", "/katex-0.19.1/fonts/not-a-font.woff2", LOGIN, "404"),
        ("GET", "/katex/katex.min.js", LOGIN, "404"),
        ("GET", "/katex-0.19.1/katex.min.js", "", "403"),
        ("POST", "/katex-0.19.1/katex.min.js", POST, "405"),
    ] {
        let reply = h.raw(method, path, HOST, login, "");
        let (headers, _) = reply.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status}")),
            "{headers}"
        );
        assert!(headers.contains("Cache-Control: no-store") && !headers.contains("immutable"));
        assert!(headers.contains("font-src 'self'") && !headers.contains("'unsafe-inline'"));
    }
}

#[test]
fn actions_require_post_with_same_origin_and_json() {
    let h = Http::new();
    let cookie = h.pair();
    let action = format!("{POST}Cookie: {cookie}\r\n");
    for (method, headers, body, code) in [
        ("GET", LOGIN.to_owned(), "", "405"),
        ("POST", LOGIN.to_owned(), "", "403"),
        (
            "POST",
            format!("{action}Content-Type: text/plain\r\n"),
            "{}",
            "415",
        ),
        (
            "POST",
            format!("{action}Content-Type: application/json\r\n"),
            "not JSON",
            "400",
        ),
    ] {
        let got = h.raw(method, "/api/stop", HOST, &headers, body);
        assert!(got.starts_with(&format!("HTTP/1.1 {code}")), "{got}");
    }
    assert!(h
        .raw("GET", "/api/status", HOST, LOGIN, "")
        .starts_with("HTTP/1.1 401"));
}

#[test]
fn the_fifth_send_is_refused_before_the_body_and_slots_return_after_errors() {
    fn head(stream: &mut BufReader<TcpStream>) -> String {
        let mut header = String::new();
        while !header.ends_with("\r\n\r\n") {
            assert!(stream.read_line(&mut header).unwrap() > 0, "{header}");
        }
        header
    }

    let h = Http::new();
    let cookie = h.pair();
    let headers = format!(
        "{POST}Cookie: {cookie}\r\nContent-Type: application/json\r\nExpect: 100-continue\r\n"
    );
    let invalid = r#"{"body":"draft","pictures":["not base64"]}"#;
    let start = || BufReader::new(h.start("POST", "/api/send", HOST, &headers, invalid.len(), ""));
    let admitted = || {
        let mut stream = start();
        assert!(head(&mut stream).starts_with("HTTP/1.1 100"));
        stream
    };
    let mut pending: Vec<_> = (0..4).map(|_| admitted()).collect();
    let mut fifth = start();
    assert!(head(&mut fifth).starts_with("HTTP/1.1 503"));
    fifth.get_mut().shutdown(Shutdown::Write).unwrap();
    let mut body = String::new();
    fifth.read_to_string(&mut body).unwrap();
    assert_eq!(
        body,
        r#"{"error":"Too many messages are being sent. Try again."}"#
    );
    assert!(h
        .raw("POST", "/api/send", HOST, POST, "{}")
        .starts_with("HTTP/1.1 401"));
    assert!(h
        .raw("GET", "/", HOST, LOGIN, "")
        .starts_with("HTTP/1.1 200"));

    let mut refused = pending.pop().unwrap();
    refused.get_mut().write_all(invalid.as_bytes()).unwrap();
    let mut response = String::new();
    refused.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("picture must be base64"), "{response}");
    pending.push(admitted());

    let mut interrupted = pending.pop().unwrap();
    interrupted.get_mut().shutdown(Shutdown::Write).unwrap();
    assert!(head(&mut interrupted).starts_with("HTTP/1.1 400"));
    pending.push(admitted());
}

#[test]
fn tiny_http_flushes_small_events_before_the_daemon_stream_ends() {
    let h = Http::new();
    let daemon = UnixListener::bind(&h.app.daemon.socket).unwrap();
    let (release, hold) = mpsc::channel();
    let fake = thread::spawn(move || {
        for (method, reply) in [
            ("me", json!({"kind": "person", "address": "@fixture"})),
            ("status", json!({"agents": []})),
        ] {
            let (mut stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: atm_protocol::Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.method, method);
            writeln!(stream, "{}", json!({"id": request.id, "result": reply})).unwrap();
            if method == "status" {
                hold.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        }
    });
    let cookie = h.pair();
    let stream = h.send(
        "GET",
        "/api/status",
        HOST,
        &format!("{LOGIN}Cookie: {cookie}\r\n"),
        "",
    );
    let mut reader = BufReader::new(stream);
    let mut seen = String::new();
    while !seen.contains("\"me\":\"@fixture\"") {
        assert_ne!(reader.read_line(&mut seen).unwrap(), 0);
    }
    assert!(seen.contains("text/event-stream"));
    assert!(seen.contains("Referrer-Policy: no-referrer"));
    assert!(seen.contains("event: status\n"));
    assert!(seen.contains("event: connection\ndata: {\"connected\":true}"));
    // Observe disconnect on the same HTTP stream, without the browser reconnecting it.
    release.send(()).unwrap();
    fake.join().unwrap();
    while !seen.contains("{\"connected\":false}") {
        assert_ne!(reader.read_line(&mut seen).unwrap(), 0);
    }
    h.app.pairing.clear().unwrap();
    reader.read_to_string(&mut seen).unwrap();
    assert!(seen.ends_with("0\r\n\r\n"));
}

#[test]
fn only_the_paired_owner_reads_usage_and_other_requests_keep_running() {
    let h = Http::new();
    let cookie = h.pair();
    let owner = format!("{LOGIN}Cookie: {cookie}\r\n");
    let other = format!("Tailscale-User-Login: other@example.test\r\nCookie: {cookie}\r\n");
    for (headers, code) in [(LOGIN, 401), (&other, 403)] {
        let response = h.raw("GET", "/api/usage", HOST, headers, "");
        assert!(
            response.starts_with(&format!("HTTP/1.1 {code}")),
            "{response}"
        );
        assert!(!response.contains("\"rows\""));
    }
    assert!(h
        .raw(
            "POST",
            "/api/usage",
            HOST,
            &format!("{POST}Cookie: {cookie}\r\n"),
            ""
        )
        .starts_with("HTTP/1.1 405"));

    let daemon = UnixListener::bind(&h.app.daemon.socket).unwrap();
    let (entered, blocked) = mpsc::channel();
    let (release, hold) = mpsc::channel();
    let wait = Duration::from_secs(10);
    let rows = json!([
        {"harness":"claude","login":"~/fixture/first","window":"5h","used_percent":96.0,"resets_at":1796750000i64,"binding":true,"error":null},
        {"harness":"openai","login":"~/fixture/missing","window":null,"used_percent":null,"resets_at":null,"binding":false,"error":"Login could not be read."},
    ]);
    let reply = rows.clone();
    let fake = thread::spawn(move || {
        let receive = |method| {
            let (stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: atm_protocol::Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.method, method);
            (stream, request.id)
        };
        let send = |stream: &mut std::os::unix::net::UnixStream, id: &str, result| {
            writeln!(stream, "{}", json!({"id": id, "result": result})).unwrap();
        };
        let person = || json!({"kind":"person", "address":"@fixture"});
        let (mut me, id) = receive("me");
        send(&mut me, &id, person());
        let (mut status, id) = receive("status");
        send(&mut status, &id, json!({"agents": []}));
        let (mut me, me_id) = receive("me");
        send(&mut me, &me_id, person());
        let (mut usage, usage_id) = receive("usage");
        entered.send(()).unwrap();
        send(
            &mut status,
            &id,
            json!({"agents":[{"id":"awake","harness":"claude","work":{"state":"idle"},"interrupt":true}]}),
        );
        hold.recv_timeout(wait).unwrap();
        send(&mut usage, &usage_id, reply);
    });
    let mut status = BufReader::new(h.send("GET", "/api/status", HOST, &owner, ""));
    let read_to = |stream: &mut BufReader<TcpStream>, needle| {
        let mut text = String::new();
        while !text.contains(needle) {
            assert!(stream.read_line(&mut text).unwrap() > 0, "{text}");
        }
    };
    read_to(&mut status, "event: status\n");
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let before = now();
    let mut usage = h.send("GET", "/api/usage", HOST, &owner, "");
    blocked.recv_timeout(wait).unwrap();
    assert!(h
        .raw("GET", "/api/session", HOST, &owner, "")
        .ends_with("\r\n\r\ntrue"));
    read_to(&mut status, "\"id\":\"awake\"");
    release.send(()).unwrap();
    let mut response = String::new();
    usage.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200") && headers.contains("Cache-Control: no-store"));
    let answer: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(answer["rows"], rows);
    assert!((before..=now()).contains(&answer["at"].as_u64().unwrap()));
    fake.join().unwrap();
    h.app.pairing.clear().unwrap();
    status.read_to_string(&mut String::new()).unwrap();
}

#[test]
fn push_routes_require_the_paired_owner_and_own_page() {
    let h = Http::new();
    let cookie = h.pair();
    let key = "/api/push/key";
    let sub = "/api/push/subscribe";
    let off = "/api/push/unsubscribe";
    let post = format!("{POST}Cookie: {cookie}\r\n");
    let own = format!("{post}Content-Type: application/json\r\n");
    let other = own.replace("person@example.test", "other@example.test");
    let cross = format!("{own}Sec-Fetch-Site: same-site\r\n");
    let no_origin = format!("{LOGIN}Cookie: {cookie}\r\nContent-Type: application/json\r\n");
    for (method, path, headers, status) in [
        ("GET", key, LOGIN, 401),
        ("POST", sub, POST, 401),
        ("POST", off, POST, 401),
        ("GET", key, &other, 403),
        ("POST", sub, &other, 403),
        ("POST", off, &other, 403),
        ("GET", key, &cross, 403),
        ("POST", sub, &cross, 403),
        ("POST", off, &cross, 403),
        ("POST", sub, &no_origin, 403),
        ("GET", sub, &own, 405),
        ("POST", key, &own, 405),
        ("POST", sub, &post, 415),
        ("POST", off, &post, 415),
        ("POST", sub, &own, 400),
        ("POST", off, &own, 400),
    ] {
        let reply = h.raw(method, path, HOST, headers, "{}");
        assert!(reply.starts_with(&format!("HTTP/1.1 {status}")), "{reply}");
    }
}

#[test]
fn push_routes_return_a_public_key_and_refuse_an_unlisted_address() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let h = Http::new();
    let cookie = h.pair();
    let own = format!("{POST}Cookie: {cookie}\r\nContent-Type: application/json\r\nSec-Fetch-Site: same-origin\r\n");
    let read_key = || {
        let reply = h.raw("GET", "/api/push/key", HOST, &own, "");
        let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with("HTTP/1.1 200") && headers.contains("Cache-Control: no-store"),
            "{reply}"
        );
        let key: String = serde_json::from_str(body).unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(key).unwrap();
        assert_eq!(bytes.len(), 65);
        assert_eq!(bytes.first(), Some(&4));
        bytes
    };
    assert_eq!(read_key(), read_key());
    let reply = h.raw(
        "POST",
        "/api/push/subscribe",
        HOST,
        &own,
        &push::test_subscription("https://other.example.test/made-up").to_string(),
    );
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    assert!(reply.ends_with(r#"{"error":"push service address is not allowed"}"#));
    let endpoint = "https://fcm.googleapis.com/fcm/send/made-up";
    let mut invalid = push::test_subscription(endpoint);
    invalid["keys"]["auth"] = json!("AA");
    let reply = h.raw(
        "POST",
        "/api/push/subscribe",
        HOST,
        &own,
        &invalid.to_string(),
    );
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    assert!(reply.ends_with(r#"{"error":"invalid push subscription keys"}"#));
    let reply = h.raw(
        "POST",
        "/api/push/subscribe",
        HOST,
        &own,
        &push::test_subscription(endpoint).to_string(),
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    let reply = h.raw(
        "POST",
        "/api/push/unsubscribe",
        HOST,
        &own,
        &json!({"endpoint": endpoint}).to_string(),
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
}

#[test]
fn push_does_not_save_after_unpair_even_if_the_request_passed_the_initial_gate() {
    let h = Http::new();
    let cookie = h.pair();
    let own = format!(
        "{POST}Cookie: {cookie}\r\nContent-Type: application/json\r\nExpect: 100-continue\r\n"
    );
    let input = push::test_subscription("https://fcm.googleapis.com/fcm/send/made-up").to_string();
    let mut stream =
        BufReader::new(h.start("POST", "/api/push/subscribe", HOST, &own, input.len(), ""));
    let mut ready = String::new();
    while !ready.ends_with("\r\n\r\n") {
        assert_ne!(stream.read_line(&mut ready).unwrap(), 0);
    }
    assert!(ready.starts_with("HTTP/1.1 100"), "{ready}");
    h.app.pairing.clear().unwrap();
    let _new_cookie = h.pair();
    stream.get_mut().write_all(input.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
    let state = fs::read_to_string(h.app.state.join("pairing.json")).unwrap();
    assert!(!state.contains("made-up"));
}

/// The update routes: the web server's own refusals first, with no daemon there to ask, then what it asks of
/// the daemon and what it hands back.
#[test]
fn only_the_paired_owner_updates_and_the_page_names_nothing_but_the_commit() {
    const ID: &str = "0123456789abcdef0123456789abcdef01234567";
    let h = Http::new();
    let cookie = h.pair();
    let owner = format!("{LOGIN}Cookie: {cookie}\r\n");
    let other = format!("Tailscale-User-Login: other@example.test\r\nCookie: {cookie}\r\n");
    let json_type = "Content-Type: application/json\r\n";
    let tap = format!("{POST}Cookie: {cookie}\r\n{json_type}");
    let commit = json!({"commit": ID}).to_string();
    let install = "/api/update/install";
    // The daemon's socket is not there: a request that got as far as the daemon would be a 503.
    for (method, path, headers, body, code) in [
        ("GET", "/api/update", LOGIN.to_owned(), "", 401),
        ("GET", "/api/update", other.clone(), "", 403),
        ("GET", "/api/update/status", LOGIN.to_owned(), "", 401),
        ("GET", "/api/update/status", other.clone(), "", 403),
        ("POST", "/api/update", tap.clone(), commit.as_str(), 405),
        ("GET", install, owner.clone(), "", 405),
        // Another site's page, or a request with no origin at all.
        ("POST", install, format!("{owner}{json_type}"), &commit, 403),
        (
            "POST",
            install,
            format!("{owner}Origin: https://other.example.test\r\n{json_type}"),
            &commit,
            403,
        ),
        // A browser that is not paired, and one that is but under another login.
        ("POST", install, format!("{POST}{json_type}"), &commit, 401),
        (
            "POST",
            install,
            format!("{other}Origin: https://desk.example.test\r\n{json_type}"),
            &commit,
            403,
        ),
        // What a plain form can send.
        (
            "POST",
            install,
            format!("{POST}Cookie: {cookie}\r\nContent-Type: text/plain\r\n"),
            &commit,
            415,
        ),
        // The page names the commit and nothing else: not who is told, and not that any commit will do.
        (
            "POST",
            install,
            tap.clone(),
            r#"{"commit":"0123456789abcdef0123456789abcdef01234567","head":false}"#,
            400,
        ),
        (
            "POST",
            install,
            tap.clone(),
            r#"{"commit":"0123456789abcdef0123456789abcdef01234567","notify":["someone"]}"#,
            400,
        ),
        ("POST", install, tap.clone(), "{}", 400),
        // A browser that says the request is not from this site's own page.
        (
            "GET",
            "/api/update",
            format!("{owner}Sec-Fetch-Site: cross-site\r\n"),
            "",
            403,
        ),
        (
            "GET",
            "/api/update/status",
            format!("{owner}Sec-Fetch-Site: same-site\r\n"),
            "",
            403,
        ),
        (
            "POST",
            install,
            format!("{tap}Sec-Fetch-Site: cross-site\r\n"),
            &commit,
            403,
        ),
    ] {
        let got = h.raw(method, path, HOST, &headers, body);
        assert!(
            got.starts_with(&format!("HTTP/1.1 {code}")),
            "{method} {path} {body}: {got}"
        );
    }

    let candidate = json!({
        "version": "1.2.3", "commit": "89abcdef0123456789abcdef0123456789abcdef", "running": null, "last": null,
        "head": {"commit": ID, "subject": "fix(atmd): one thing", "ahead": 2},
    });
    let status = json!({"version": "1.2.3", "commit": null, "running": {"commit": ID, "step": "build"}, "last": null});
    let started = json!({"commit": ID, "unit": "atm-update", "log": "/state/update/logs/x.log"});
    let moved = "main has moved to 89abcdef0123 (another thing): look again";
    let unmarked = "only the owner can update atm: channel 'web' is not marked for it (update = true in its [[channel]] table)";
    let no_bus = "cannot start the updater: Failed to connect to user scope bus";
    let timed_out = "systemd-run: the updater may have started all the same";
    let replies = [
        json!({"result": candidate}),
        json!({"result": status}),
        json!({"result": started}),
        json!({"error": {"code": "conflict", "message": moved}}),
        json!({"error": {"code": "refused", "message": unmarked}}),
        json!({"error": {"code": "internal", "message": no_bus}}),
        json!({"error": {"code": "timeout", "message": timed_out}}),
        json!({"result": started}),
    ];
    let daemon = UnixListener::bind(&h.app.daemon.socket).unwrap();
    let app = Arc::clone(&h.app);
    let fake = thread::spawn(move || {
        let receive = || {
            let (stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: atm_protocol::Request = serde_json::from_str(&line).unwrap();
            (stream, request)
        };
        let mut asked = Vec::new();
        let last = replies.len() - 1;
        for (nth, mut reply) in replies.into_iter().enumerate() {
            let (mut me, request) = receive();
            assert_eq!(request.method, "me");
            let person = json!({"kind":"person", "address":"@fixture"});
            writeln!(me, "{}", json!({"id": request.id, "result": person})).unwrap();
            let (mut stream, request) = receive();
            if nth == last {
                // Every device is unpaired while the daemon starts the last update.
                app.pairing.clear().unwrap();
            }
            reply["id"] = json!(request.id);
            writeln!(stream, "{reply}").unwrap();
            asked.push((request.method, request.params));
        }
        asked
    });
    let answer = |method, path, headers: &str, body| {
        let response = h.raw(method, path, HOST, headers, body);
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let code = head.split(' ').nth(1).unwrap().to_owned();
        assert!(head.contains("Cache-Control: no-store"), "{head}");
        (
            code,
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
        )
    };
    // As a browser asks from this site's own page.
    let own_page = format!("{owner}Sec-Fetch-Site: same-origin\r\n");
    assert_eq!(
        answer("GET", "/api/update", &own_page, ""),
        ("200".to_owned(), candidate)
    );
    assert_eq!(
        answer("GET", "/api/update/status", &owner, ""),
        ("200".to_owned(), status)
    );
    assert_eq!(
        answer(
            "POST",
            install,
            &format!("{tap}Sec-Fetch-Site: same-origin\r\n"),
            &commit
        ),
        ("200".to_owned(), started.clone())
    );
    // What the daemon refuses reaches the page in the daemon's words.
    for (code, error) in [
        ("409", json!({"error": moved})),
        ("403", json!({"error": unmarked})),
        // These both map to 502, but only a definitely rejected install carries the flag.
        ("502", json!({"error": no_bus, "refused": true})),
        ("502", json!({"error": timed_out})),
    ] {
        assert_eq!(
            answer("POST", install, &tap, &commit),
            (code.to_owned(), error)
        );
    }
    // An update that was started is running, whoever hears of it: a browser that was unpaired while the
    // daemon started it is still told so.
    assert_eq!(
        answer("POST", install, &tap, &commit),
        ("200".to_owned(), started)
    );
    assert!(h
        .raw("GET", "/api/update/status", HOST, &owner, "")
        .starts_with("HTTP/1.1 401"));
    let tapped = (
        "update.install".to_owned(),
        json!({"commit": ID, "head": true}),
    );
    assert_eq!(
        fake.join().unwrap(),
        [
            ("update.candidate".to_owned(), json!({})),
            ("update.status".to_owned(), json!({})),
            tapped.clone(),
            tapped.clone(),
            tapped.clone(),
            tapped.clone(),
            tapped.clone(),
            tapped,
        ]
    );
}

#[test]
fn file_answers_have_their_own_policy_and_require_the_paired_owner() {
    let h = Http::new();
    let cookie = h.pair();
    let owner = format!("{LOGIN}Cookie: {cookie}\r\n");
    let other = format!("Tailscale-User-Login: other@example.test\r\nCookie: {cookie}\r\n");
    let route = "/api/files/m1?path=%2Fdemo%2Fr%C3%A9sum%C3%A9+%26%2B.html";
    let isolated = |response: &str| {
        let headers = response.split_once("\r\n\r\n").unwrap().0;
        for field in [
            "Content-Security-Policy: sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'",
            "Cache-Control: no-store",
            "X-Content-Type-Options: nosniff",
            "Referrer-Policy: no-referrer",
        ] {
            assert!(headers.lines().any(|line| line == field), "{headers}");
        }
    };
    let page = h.raw("GET", "/", HOST, LOGIN, "");
    assert!(page.lines().any(|line| line == "Content-Security-Policy: default-src 'none'; script-src 'self'; worker-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'; frame-src 'self'"));
    for route in [route, "/api/docs/m1?path=%2Fdemo%2Fnotes.md"] {
        for (headers, code) in [(LOGIN, 401), (&other, 403)] {
            let response = h.raw("GET", route, HOST, headers, "");
            assert!(
                response.starts_with(&format!("HTTP/1.1 {code}")),
                "{response}"
            );
            isolated(&response);
            assert!(response.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        }
        let (path, _) = route.split_once('?').unwrap();
        for bad in ["path=%GG", "path=%FF", "path=x&path=y", "path="] {
            let response = h.raw("GET", &format!("{path}?{bad}"), HOST, &owner, "");
            assert!(response.starts_with("HTTP/1.1 400"), "{response}");
            isolated(&response);
        }
        let wrong_method = h.raw(
            "POST",
            route,
            HOST,
            &format!("{POST}Cookie: {cookie}\r\n"),
            "",
        );
        assert!(wrong_method.starts_with("HTTP/1.1 405"));
        isolated(&wrong_method);
    }
}

#[test]
fn file_responses_wait_for_the_exact_daemon_stream_and_encode_attachment_names() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let h = Http::new();
    let owner = format!("{LOGIN}Cookie: {}\r\n", h.pair());
    let route = "/api/files/m1?path=~%2Fdemo%2Fr%C3%A9sum%C3%A9+%26%2B.html";
    let daemon = UnixListener::bind(&h.app.daemon.socket).unwrap();
    let (written, staged) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let html = format!("<!doctype html><p>{}</p>", "x".repeat(70_000));
    let body = html.clone();
    let fake = thread::spawn(move || {
        let receive = |method| {
            let (stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: atm_protocol::Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.method, method);
            (stream, request)
        };
        let (start, end) = body.split_at(35_000);
        for (name, bytes, parts) in [
            ("report.HTML", body.len(), vec![start, end]),
            ("quo\"te\né.zip", 7, vec!["content"]),
            ("empty.txt", 0, vec![]),
            ("cut.txt", 8, vec!["short"]),
            ("excess.txt", 3, vec!["abc", "d"]),
            ("refused.txt", 0, vec![]),
        ] {
            let (mut me, request) = receive("me");
            writeln!(
                me,
                "{}",
                json!({"id":request.id,"result":{"kind":"person","address":"@fixture"}})
            )
            .unwrap();
            let (mut socket, request) = receive("history.file");
            assert_eq!(
                request.params,
                json!({"id":"m1","path":"~/demo/résumé &+.html"})
            );
            if name == "refused.txt" {
                writeln!(
                    socket,
                    "{}",
                    json!({"id":request.id,"error":{"code":"refused","message":"the file is gone"}})
                )
                .unwrap();
                continue;
            }
            writeln!(
                socket,
                "{}",
                json!({"id":request.id,"result":{"file":{"name":name,"bytes":bytes}}})
            )
            .unwrap();
            for part in parts {
                writeln!(
                    socket,
                    "{}",
                    json!({"id":request.id,"result":{"chunk":STANDARD.encode(part)}})
                )
                .unwrap();
            }
            if name == "report.HTML" {
                written.send(()).unwrap();
                held.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    });
    let mut reply = h.send("GET", route, HOST, &owner, "");
    staged.recv_timeout(Duration::from_secs(5)).unwrap();
    reply
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    assert!(
        matches!(reply.read(&mut [0]), Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)),
        "HTTP started before the daemon closed"
    );
    release.send(()).unwrap();
    reply
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut response = String::new();
    reply.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("Content-Type: text/html; charset=utf-8"));
    assert!(headers.contains(&format!("Content-Length: {}", html.len())));
    assert!(!headers.contains("Transfer-Encoding:"));
    assert!(headers.contains("Content-Security-Policy: sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'"));
    assert_eq!(body, html);
    let grab = || h.raw("GET", route, HOST, &owner, "");
    let attachment = grab();
    assert!(attachment.starts_with("HTTP/1.1 200"));
    assert!(attachment.contains("Content-Type: application/octet-stream\r\n"));
    assert!(attachment.contains("X-Content-Type-Options: nosniff\r\n"));
    assert!(attachment.contains("Content-Disposition: attachment; filename*=UTF-8''%71%75%6F%22%74%65%0A%C3%A9%2E%7A%69%70\r\n"));
    assert!(attachment.ends_with("\r\n\r\ncontent"));
    let empty = grab();
    assert!(empty.starts_with("HTTP/1.1 200"));
    assert!(empty.contains("Content-Length: 0\r\n"));
    for (code, reason) in [
        (502, "atmd returned an incomplete or invalid file"),
        (502, "atmd returned an incomplete or invalid file"),
        (403, "the file is gone"),
    ] {
        let response = grab();
        assert!(
            response.starts_with(&format!("HTTP/1.1 {code}")),
            "{response}"
        );
        assert!(response.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        assert!(response.contains("Content-Security-Policy: sandbox;"));
        assert_eq!(response.split_once("\r\n\r\n").unwrap().1, reason);
    }
    fake.join().unwrap();
}

#[test]
fn document_route_renders_only_markdown_after_staging_and_keeps_source_raw() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    let h = Http::new();
    let owner = format!("{LOGIN}Cookie: {}\r\n", h.pair());
    let markdown = b"# Note\n\nA \xff value.\n\n<script>raw</script>";
    let daemon = UnixListener::bind(&h.app.daemon.socket).unwrap();
    let (sent, staged) = mpsc::channel();
    let (release, held) = mpsc::channel();
    let fake = thread::spawn(move || {
        let receive = |method| {
            let (stream, _) = daemon.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let request: atm_protocol::Request = serde_json::from_str(&line).unwrap();
            assert_eq!(request.method, method);
            (stream, request)
        };
        for (name, length, body) in [
            ("notes.MARKDOWN", markdown.len(), markdown.as_slice()),
            ("notes.MARKDOWN", markdown.len(), markdown.as_slice()),
            ("short.md", 10, b"short".as_slice()),
            ("other.txt", 0, b"".as_slice()),
            ("gone.md", 0, b"".as_slice()),
            ("revoked.md", markdown.len(), markdown.as_slice()),
        ] {
            let (mut me, request) = receive("me");
            writeln!(
                me,
                "{}",
                json!({"id":request.id,"result":{"kind":"person","address":"@fixture"}})
            )
            .unwrap();
            let (mut file, request) = receive("history.file");
            let name = name.to_owned();
            assert_eq!(
                request.params,
                json!({"id":"m1","path":format!("/demo/{name}")})
            );
            if name == "gone.md" {
                writeln!(
                    file,
                    "{}",
                    json!({"id":request.id,"error":{"code":"refused","message":"the file is gone"}})
                )
                .unwrap();
                continue;
            }
            writeln!(
                file,
                "{}",
                json!({"id":request.id,"result":{"file":{"name":name,"bytes":length}}})
            )
            .unwrap();
            for part in body.chunks(7) {
                writeln!(
                    file,
                    "{}",
                    json!({"id":request.id,"result":{"chunk":STANDARD.encode(part)}})
                )
                .unwrap();
            }
            if name == "revoked.md" {
                sent.send(()).unwrap();
                held.recv().unwrap(); // Hold EOF until after the device is unpaired.
            }
        }
    });
    let rendered = h.raw(
        "GET",
        "/api/docs/m1?path=%2Fdemo%2Fnotes.MARKDOWN",
        HOST,
        &owner,
        "",
    );
    let (headers, body) = rendered.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("Content-Type: text/html; charset=utf-8"));
    assert!(headers.contains(&format!("Content-Length: {}", body.len())));
    for header in ["Content-Security-Policy: sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'", "Cache-Control: no-store", "Referrer-Policy: no-referrer", "X-Content-Type-Options: nosniff"] {
        assert!(headers.lines().any(|line| line == header), "{headers}");
    }
    assert_eq!(
        body,
        "<h1>Note</h1><p>A � value.</p><pre>&lt;script&gt;raw&lt;/script&gt;</pre>"
    );
    let mut raw = Vec::new();
    h.send(
        "GET",
        "/api/files/m1?path=%2Fdemo%2Fnotes.MARKDOWN",
        HOST,
        &owner,
        "",
    )
    .read_to_end(&mut raw)
    .unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let headers = std::str::from_utf8(&raw[..split]).unwrap();
    assert!(headers.starts_with("HTTP/1.1 200"));
    assert!(headers.contains("Content-Type: text/plain; charset=utf-8"));
    assert!(headers.contains("Content-Security-Policy: sandbox;"));
    assert!(!headers.contains("Content-Disposition:"));
    assert_eq!(&raw[split + 4..], markdown);
    for (name, status, reason) in [
        (
            "short.md",
            502,
            "atmd returned an incomplete or invalid file",
        ),
        (
            "other.txt",
            415,
            "only Markdown files can be rendered as documents",
        ),
        ("gone.md", 403, "the file is gone"),
    ] {
        let reply = h.raw(
            "GET",
            &format!("/api/docs/m1?path=%2Fdemo%2F{name}"),
            HOST,
            &owner,
            "",
        );
        let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(
            headers.starts_with(&format!("HTTP/1.1 {status}")),
            "{headers}"
        );
        assert!(headers.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(headers.contains("Content-Security-Policy: sandbox;"));
        assert_eq!(body, reason);
    }
    let path = "/api/docs/m1?path=%2Fdemo%2Frevoked.md";
    let mut pending = h.send("GET", path, HOST, &owner, "");
    staged.recv().unwrap();
    h.app.pairing.clear().unwrap();
    release.send(()).unwrap();
    let mut answer = String::new();
    pending.read_to_string(&mut answer).unwrap();
    // A complete staged body like the one above would render. Revocation rejects it at the
    // document branch's gate before the writer, and before staging on the next request.
    for answer in [answer, h.raw("GET", path, HOST, &owner, "")] {
        assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
        assert!(answer.ends_with("\r\n\r\ndevice not paired"), "{answer}");
    }
    fake.join().unwrap();
}

#[test]
fn pairing_gate_failures_do_not_spend_a_try() {
    let h = Http::new();
    let code = h.app.pairing.issue().unwrap();
    let path = h._dir.path().join("pairing.json");
    let before = fs::read(&path).unwrap();
    let right = json!({"code": code}).to_string();
    let json = format!("{POST}Content-Type: application/json\r\n");
    let local = format!("127.0.0.1:{}", h.port);
    let local_json = format!("{LOGIN}Origin: http://{local}\r\nContent-Type: application/json\r\n");
    for (method, host, headers, body, status) in [
        ("POST", local.as_str(), local_json.as_str(), right.as_str(), 403),
        ("POST", "foreign.example.test", json.as_str(), right.as_str(), 403),
        ("POST", HOST, "Origin: https://other.example.test\r\nTailscale-User-Login: person@example.test\r\nContent-Type: application/json\r\n", right.as_str(), 403),
        ("POST", HOST, "Origin: https://desk.example.test\r\nContent-Type: application/json\r\n", right.as_str(), 403),
        ("POST", HOST, "Origin: https://desk.example.test\r\nTailscale-User-Login: other@example.test\r\nContent-Type: application/json\r\n", right.as_str(), 403),
        ("GET", HOST, json.as_str(), right.as_str(), 405),
        ("POST", HOST, POST, right.as_str(), 415),
        ("POST", HOST, json.as_str(), "not JSON", 400),
    ] {
        let result = h.raw(method, "/api/pair", host, headers, body);
        assert!(result.starts_with(&format!("HTTP/1.1 {status}")), "{result}");
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    // A wrong or absent code is indistinguishable; the legitimate code is still usable.
    let body = |text: String| text.split_once("\r\n\r\n").unwrap().1.to_owned();
    let missing = body(h.raw("POST", "/api/pair", HOST, &json, "{}"));
    let wrong = body(h.raw("POST", "/api/pair", HOST, &json, r#"{"code":"wrong"}"#));
    assert_eq!(missing, wrong);
    assert!(wrong.contains(pairing::BAD_CODE));
    assert!(h
        .raw("POST", "/api/pair", HOST, &json, &right)
        .starts_with("HTTP/1.1 200"));
    assert_eq!(
        body(h.raw("POST", "/api/pair", HOST, &json, &right)),
        missing
    );
}

#[test]
fn only_a_valid_cookie_allows_data_and_session_is_a_read_only_boolean() {
    let h = Http::new();
    let wrong = format!("{LOGIN}Cookie: __Host-atm-web={}\r\n", "x".repeat(43));
    for headers in [LOGIN, &wrong] {
        assert!(h
            .raw("GET", "/api/status", HOST, headers, "")
            .starts_with("HTTP/1.1 401"));
        let session = h.raw("GET", "/api/session", HOST, headers, "");
        assert!(!session.contains("Set-Cookie:"));
        assert_eq!(session.split_once("\r\n\r\n").unwrap().1, "false");
    }
    let cookie = h.pair();
    let headers = format!("{LOGIN}Cookie: {cookie}\r\n");
    let path = h._dir.path().join("pairing.json");
    let before = fs::read(&path).unwrap();
    let session = h.raw("GET", "/api/session", HOST, &headers, "");
    assert!(!session.contains("Set-Cookie:"));
    assert_eq!(session.split_once("\r\n\r\n").unwrap().1, "true");
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn a_wrong_attempt_is_checked_now_and_delays_only_one_reply_at_a_time() {
    let h = Http::new();
    let code = h.app.pairing.issue().unwrap();
    let path = h._dir.path().join("pairing.json");
    let before = fs::read(&path).unwrap();
    let headers = format!("{POST}Content-Type: application/json\r\n");
    let start = Instant::now();
    let mut first = h.send("POST", "/api/pair", HOST, &headers, "{}");
    let checked = loop {
        let state = fs::read(&path).unwrap();
        if state != before {
            break state;
        }
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "check was delayed"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let input = json!({"code": code}).to_string();
    let busy = h.raw("POST", "/api/pair", HOST, &headers, &input);
    assert!(busy.starts_with("HTTP/1.1 503"), "{busy}");
    assert_eq!(fs::read(&path).unwrap(), checked);
    let mut answer = String::new();
    first.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 401"), "{answer}");
    assert!(start.elapsed() >= BAD_CODE_DELAY);
    assert!(h
        .raw("POST", "/api/pair", HOST, &headers, &input)
        .starts_with("HTTP/1.1 200"));
}

fn node_available() -> bool {
    match std::process::Command::new("node")
        .args([
            "-e",
            "process.exit(typeof AbortSignal?.any === 'function' ? 0 : 1)",
        ])
        .output()
    {
        Ok(out) if out.status.success() => true,
        _ => {
            eprintln!("skipped: node with AbortSignal.any is not installed");
            false
        }
    }
}

fn run_node_module(script: &str, args: &[&std::path::Path]) {
    let mut cmd = std::process::Command::new("node");
    cmd.args(["--input-type=module", "-e", script, "--"]);
    for arg in args {
        cmd.arg(arg);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "node failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn katex_typesets_both_visual_html_and_hidden_mathml() {
    let css = std::str::from_utf8(assets::get("/katex-0.19.1/katex.min.css").unwrap().1).unwrap();
    assert!(css.contains(".katex .katex-mathml{"));
    assert!(css.contains("clip-path:inset(50%)"));
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';

const [mathPath, katexPath] = process.argv.slice(1);
const require = createRequire(import.meta.url);
const katex = require(katexPath);

globalThis.setTimeout = () => 0;
const calls = [];
globalThis.window = {
  katex: {
    render(tex, target, options) {
      calls.push({ tex, options });
      target.html = katex.renderToString(tex, options);
    },
  },
};

const { typesetMath } = await import(pathToFileURL(mathPath).href);
function makeEl(text, classes) {
  let replacedWith = null;
  return {
    textContent: text,
    html: '',
    classList: {
      set: new Set(classes),
      contains(name) { return this.set.has(name); },
      add(name) { this.set.add(name); },
    },
    cloneNode() { return makeEl('', [...this.classList.set]); },
    replaceWith(next) { replacedWith = next; },
    get replacedWith() { return replacedWith; },
  };
}
const inline = makeEl('$x^2$', ['math']);
const display = makeEl('$$\\frac{a}{b}$$', ['math', 'display']);
typesetMath({ querySelectorAll: () => [inline, display] }, fn => fn());

assert.equal(calls.length, 2);
for (const [i, el] of [inline, display].entries()) {
  assert.equal(calls[i].options.output, 'htmlAndMathml');
  const rendered = el.replacedWith;
  assert.ok(rendered && rendered.classList.contains('typeset'));
  assert.ok(rendered.html.includes('<span class="katex-mathml"><math '));
  assert.ok(rendered.html.includes('<span class="katex-html" aria-hidden="true">'));
}
"#,
        &[
            &assets_dir.join("math.js"),
            &assets_dir.join("katex/katex.min.js"),
        ],
    );
}

#[test]
fn usage_meter_keeps_retry_affordance_on_request_failure_but_hides_on_denial() {
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';

const [usagePath] = process.argv.slice(1);
globalThis.document = { hidden: false, addEventListener() {} };
globalThis.addEventListener = () => {};

const { usagePanel } = await import(pathToFileURL(usagePath).href);
const esc = v => String(v ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));

function makeMeter() {
  const attrs = new Map();
  return {
    hidden: true,
    dataset: {},
    innerHTML: '',
    attrs,
    setAttribute(k, v) { attrs.set(k, v); },
  };
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

// 1. First request fails (daemon restart, 503): keep retry affordance visible, retry on open, recover on success.
{
  const meter = makeMeter();
  const calls = [];
  const panel = usagePanel(meter, {
    load: () => { const d = deferred(); calls.push(d); return d.promise; },
    changed() {},
    closeIcon: 'x',
    esc,
  });
  panel.start();
  assert.equal(calls.length, 1);
  assert.equal(meter.hidden, true, 'hidden while first request is in flight');

  calls[0].reject(Object.assign(Error('Not connected to atmd'), { status: 503 }));
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, false, 'meter stays visible after first request fails');
  assert.equal(meter.innerHTML, '<span>!</span>');
  assert.match(meter.attrs.get('aria-label') || '', /retry/i);
  assert.ok(panel.markup().includes('Not connected to atmd'));
  assert.ok(panel.markup().includes('data-do="refreshusage"'));

  // Clicking the meter opens the sheet and immediately retries without flickering hidden.
  panel.open();
  assert.equal(calls.length, 2);
  assert.equal(meter.hidden, false, 'meter stays visible while retrying');
  assert.ok(panel.markup().includes('reading…'));

  calls[1].resolve({
    at: Date.now(),
    rows: [{ harness: 'claude', login: '~/fixture', window: '5h', used_percent: 42, resets_at: null, binding: true, error: null }],
  });
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, false);
  assert.ok(meter.innerHTML.includes('42%'));
  assert.ok(!panel.markup().includes('Not connected to atmd'));

  // Subsequent 403 hides the meter and clears the old answer.
  panel.refresh();
  assert.equal(calls.length, 3);
  calls[2].reject(Object.assign(Error('only the owner can read usage'), { status: 403 }));
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, true, '403 hides meter even after an earlier answer');
  assert.equal(meter.innerHTML, '');
  assert.ok(panel.markup().includes('only the owner can read usage'));
  assert.ok(panel.markup().includes('Not read yet'));
}

// 2. First request denied with 403 or 401: keep meter hidden.
for (const status of [403, 401]) {
  const meter = makeMeter();
  const panel = usagePanel(meter, {
    load: () => Promise.reject(Object.assign(Error('denied'), { status })),
    changed() {},
    closeIcon: 'x',
    esc,
  });
  panel.start();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, true, `status ${status} must keep meter hidden`);
  assert.equal(meter.innerHTML, '');
}

// 3. Network error without HTTP status keeps the retry affordance; clear() hides it again.
{
  const meter = makeMeter();
  const panel = usagePanel(meter, {
    load: () => Promise.reject(new TypeError('Failed to fetch')),
    changed() {},
    closeIcon: 'x',
    esc,
  });
  panel.start();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, false, 'network error keeps retry affordance visible');
  assert.equal(meter.innerHTML, '<span>!</span>');
  panel.clear();
  assert.equal(meter.hidden, true, 'clear hides meter');
  assert.equal(meter.innerHTML, '');
}

// 4. Empty rows with 200 stays hidden (no logins configured).
{
  const meter = makeMeter();
  const panel = usagePanel(meter, {
    load: () => Promise.resolve({ at: Date.now(), rows: [] }),
    changed() {},
    closeIcon: 'x',
    esc,
  });
  panel.start();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(meter.hidden, true);
}
"#,
        &[&assets_dir.join("usage.js")],
    );
}

#[test]
fn update_sheet_shows_what_atmd_read_and_sends_back_exactly_that_commit() {
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
import { test } from 'node:test';

// The panel asks again with a timer. Keep the timers here and fire them by hand: nothing in this test waits.
const timers = new Map();
let timerIds = 0;
globalThis.setTimeout = (fn, ms) => { timers.set(++timerIds, { fn, ms }); return timerIds; };
globalThis.clearTimeout = id => { timers.delete(id); };
function fire() {
  assert.equal(timers.size, 1, 'one timer is waiting');
  const [[id, { fn, ms }]] = timers;
  timers.delete(id);
  assert.equal(ms, 3000);
  fn();
}

const { updatePanel, progress, distance, short } = await import(pathToFileURL(process.argv[1]).href);
const esc = v => String(v ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const settle = () => new Promise(setImmediate);
const LIVE = '89abcdef0123456789abcdef0123456789abcdef', HEAD = '0123456789abcdef0123456789abcdef01234567';

// The pure parts.
assert.equal(short(HEAD), '0123456789ab');
assert.equal(distance({ commit: LIVE, ahead: 0 }, LIVE), 'same as live');
assert.equal(distance({ commit: HEAD, ahead: 1 }, LIVE), '1 commit after live');
assert.equal(distance({ commit: HEAD, ahead: 14 }, LIVE), '14 commits after live');
assert.equal(distance({ commit: HEAD, ahead: null }, LIVE), 'cannot be compared with what is live');
assert.equal(distance({ commit: HEAD, ahead: null }, null), 'cannot be compared with what is live');
{
  const ended = at => ({ commit: HEAD, line: 'atm 1.2.4 (0123456789ab) not installed', reason: 'the checks failed', log: '/l', at });
  const sent = { commit: HEAD, before: JSON.stringify([HEAD, ended(7).line]), confirmed: true };
  assert.deepEqual(progress(sent, { running: null, last: null }), { state: 'started', text: 'Update to 0123456789ab started' });
  assert.deepEqual(progress(sent, { running: { commit: HEAD, step: 'build' }, last: null }),
    { state: 'running', text: 'Installing 0123456789ab: build' });
  // The outcome the last try of this same commit left is not this try's.
  assert.equal(progress(sent, { running: null, last: ended(8) }).state, 'started');
  assert.deepEqual(progress(sent, { running: null, last: { ...ended(8), run_id: 'new-attempt' } }),
    { state: 'ended', text: 'atm 1.2.4 (0123456789ab) not installed', reason: 'the checks failed' });
  // Another commit's outcome is not this one's either.
  assert.equal(progress(sent, { running: null, last: { ...ended(8), commit: LIVE } }).state, 'started');
  // An outcome that is written while the updater still holds on counts once it has let go.
  assert.equal(progress(sent, { running: { commit: HEAD, step: 'health' }, last: ended(8) }).state, 'running');
}

function makeMark() {
  const attrs = new Map(), listeners = {};
  let text = '';
  return { hidden: true, scrollTop: 0, attrs, listeners,
    get textContent() { return text; },
    set textContent(value) { text = value; this.scrollTop = 0; },
    getAttribute(k) { return attrs.get(k); },
    setAttribute(k, v) { attrs.set(k, v); },
    addEventListener(kind, fn) { listeners[kind] = fn; },
  };
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}
function rig({ open = true } = {}) {
  const calls = { look: [], status: [], install: [] }, mark = makeMark(), banner = makeMark(), bannerText = makeMark();
  const bannerStatus = makeMark();
  const ask = kind => (...args) => { const d = deferred(); d.args = args; calls[kind].push(d); return d.promise; };
  const view = { open };
  const panel = updatePanel(mark, {
    look: ask('look'), status: ask('status'), install: ask('install'), banner, bannerText, bannerStatus,
    changed() {}, shown: () => view.open, closeIcon: 'x', esc,
  });
  return { calls, mark, banner, bannerText, bannerStatus, panel, view };
}
const saved = new Map();
Object.defineProperty(globalThis, 'localStorage', { value: {
  getItem: key => saved.get(key) ?? null,
  setItem: (key, value) => saved.set(key, value),
  removeItem: key => saved.delete(key),
} });
const status = (more = {}) => ({ version: '1.2.3', commit: LIVE, running: null, last: null, ...more });
const candidate = (more = {}) => ({ ...status(), head: { commit: HEAD, subject: '<b>fix</b> & "more"', ahead: 3 }, ...more });
const has = (panel, text) => panel.markup().includes(text);

const result = { commit: HEAD, line: 'atm installed', run_id: 'first' };
let selectedText = '';
globalThis.getSelection = () => ({ toString: () => selectedText });
const expanded = bannerText => bannerText.getAttribute('aria-expanded');
async function showResult() {
  const fixture = rig();
  fixture.panel.start();
  fixture.calls.status[0].resolve(status({ last: result }));
  await settle();
  assert.equal(fixture.banner.hidden, false);
  assert.equal(expanded(fixture.bannerText), 'false');
  assert.equal(fixture.bannerStatus.textContent, result.line);
  return fixture;
}
for (const input of ['click', 'Enter', ' ']) {
  await test(`update result toggles by ${input === ' ' ? 'Space' : input}`, async () => {
    const { bannerText } = await showResult();
    function press() {
      if (input === 'click') {
        assert.ok(bannerText.listeners.click, 'the result handles a click');
        bannerText.listeners.click();
        return;
      }
      let prevented = false;
      assert.ok(bannerText.listeners.keydown, 'the result handles keyboard activation');
      bannerText.listeners.keydown({ key: input, preventDefault() { prevented = true; }, stopPropagation() {} });
      assert.equal(prevented, true, 'activation does not scroll the page or trigger another action');
    }
    press();
    assert.equal(expanded(bannerText), 'true');
    press();
    assert.equal(expanded(bannerText), 'false');
  });
}

await test('selecting result text does not collapse it or reset its scroll', async () => {
  const { bannerText } = await showResult();
  bannerText.listeners.click();
  bannerText.scrollTop = 120;
  selectedText = 'installed';
  bannerText.listeners.click();
  selectedText = '';
  assert.deepEqual([expanded(bannerText), bannerText.scrollTop], ['true', 120]);
});
for (const [mod, key] of [['ctrlKey', ' '], ['metaKey', 'Enter'], ['altKey', 'Enter']]) {
  await test(`the result leaves ${mod}+${key === ' ' ? 'Space' : key} alone`, async () => {
    const { bannerText } = await showResult();
    const handled = [];
    bannerText.listeners.keydown({ key, [mod]: true,
      preventDefault() { handled.push('preventDefault'); },
      stopPropagation() { handled.push('stopPropagation'); },
    });
    assert.deepEqual({ handled, expanded: expanded(bannerText) }, { handled: [], expanded: 'false' });
  });
}

await test('another status read of the same result preserves expansion and scroll', async () => {
  const { calls, panel, bannerText } = await showResult();
  bannerText.listeners.click();
  bannerText.scrollTop = 120;
  panel.start(); // Follow stops once the result is visible; ask again through the same status path.
  calls.status[1].resolve(status({ last: { ...result, at: 10 } }));
  await settle();
  assert.equal(expanded(bannerText), 'true');
  assert.equal(bannerText.scrollTop, 120);
});
await test('another result starts closed even with identical wording', async () => {
  const { calls, panel, bannerText } = await showResult();
  bannerText.listeners.click();
  panel.start();
  calls.status[1].resolve(status({ last: { ...result, run_id: 'second' } }));
  await settle();
  assert.equal(expanded(bannerText), 'false');
});
await test('a running update hides and collapses the result', async () => {
  const { calls, panel, banner, bannerText } = await showResult();
  bannerText.listeners.click();
  panel.start();
  calls.status[1].resolve(status({ last: result, running: { commit: HEAD, step: 'build' } }));
  await settle();
  const whileRunning = [banner.hidden, expanded(bannerText)];
  fire();
  calls.status[2].resolve(status({ last: { ...result, run_id: 'third' } }));
  await settle();
  assert.deepEqual(whileRunning, [true, 'false']);
  assert.equal(banner.hidden, false);
  assert.equal(expanded(bannerText), 'false');
});
await test('unpairing closes the result even if it is shown again', async () => {
  const { calls, panel, banner, bannerText } = await showResult();
  bannerText.listeners.click();
  panel.clear();
  assert.equal(banner.hidden, true);
  assert.equal(bannerText.textContent, '');
  assert.equal(expanded(bannerText), 'false');
  panel.start();
  calls.status[1].resolve(status({ last: result }));
  await settle();
  assert.equal(banner.hidden, false);
  assert.equal(expanded(bannerText), 'false');
});
await test('dismiss collapses and still remembers the exact result', async () => {
  const { panel, banner, bannerText } = await showResult();
  bannerText.listeners.click();
  panel.dismiss();
  assert.equal(banner.hidden, true);
  assert.equal(saved.get('atm.dismissed-update'), JSON.stringify([result.run_id, result.line]));
  saved.clear();
  assert.equal(expanded(bannerText), 'false');
});

// 1. The whole tap: what is shown, the second tap, the steps, the restart, the outcome line.
{
  const { calls, mark, banner, bannerText, panel, view } = rig();
  panel.start();
  assert.equal(mark.hidden, true, 'hidden until atmd says what is live');
  assert.equal(banner.hidden, true, 'hidden until there is a result');
  calls.status[0].resolve(status());
  await settle();
  assert.equal(mark.hidden, false);
  assert.equal(mark.textContent, '1.2.3');
  assert.equal(timers.size, 0, 'nothing is asked again while no update is at work');

  panel.open();
  assert.equal(calls.look.length, 1);
  assert.ok(has(panel, 'Looking at main…'));
  assert.ok(!has(panel, 'data-do="updateask"'), 'nothing to install before main was read');
  calls.look[0].resolve(candidate());
  await settle();
  assert.ok(has(panel, 'atm 1.2.3 (89abcdef0123)'));
  assert.ok(has(panel, `<code>${HEAD}</code>`), 'the full id is shown');
  assert.ok(has(panel, '&lt;b&gt;fix&lt;/b&gt; &amp; &quot;more&quot;'), 'the subject is text, never markup');
  assert.ok(!has(panel, '<b>fix'));
  assert.ok(has(panel, '3 commits after live'));
  assert.ok(has(panel, 'data-do="updateask"') && has(panel, 'Install 0123456789ab'));
  assert.ok(!has(panel, 'data-do="updateinstall"'), 'one tap does not install');

  panel.confirm();
  assert.equal(calls.install.length, 0, 'a confirmation nobody was asked for does nothing');
  panel.ask();
  assert.ok(has(panel, 'data-do="updateinstall"') && has(panel, 'data-do="updatecancel"') && !has(panel, 'data-do="updateask"'));
  panel.cancel();
  assert.ok(has(panel, 'data-do="updateask"') && !has(panel, 'data-do="updateinstall"'));
  panel.ask();
  panel.confirm();
  assert.equal(calls.install.length, 0, 'what the last update left is read first');
  assert.ok(has(panel, 'Starting the update…'));
  calls.status[1].resolve(status());
  await settle();
  assert.deepEqual(calls.install.map(c => c.args[0]), [HEAD], 'the commit that was shown, and only it');
  assert.ok(calls.install[0].args[1] instanceof AbortSignal, 'the POST shares the request deadline');
  calls.install[0].resolve({ commit: HEAD, unit: 'atm-update', log: '/l' });
  await settle();
  assert.ok(has(panel, 'Update to 0123456789ab started'));
  assert.ok(!has(panel, 'data-do="updateask"'), 'no second update while one is at work');

  view.open = false;
  fire();
  calls.status[2].resolve(status({ running: { commit: HEAD, step: 'build' } }));
  await settle();
  assert.ok(has(panel, 'Installing 0123456789ab: build'));
  // atmd and atm web restart: the page keeps asking.
  fire();
  calls.status[3].reject(new TypeError('Failed to fetch'));
  await settle();
  assert.ok(has(panel, 'atm is not answering (it restarts during an update). Asking again…'));
  assert.ok(!has(panel, 'Failed to fetch'));
  fire();
  calls.status[4].resolve({ version: '1.2.4', commit: HEAD, running: null,
    last: { commit: HEAD, line: 'atm 1.2.4 (0123456789ab) live', reason: null, log: '/state/update/logs/x.log', at: 5 } });
  await settle();
  assert.ok(has(panel, '<dt>Last</dt><dd>atm 1.2.4 (0123456789ab) live</dd>'));
  assert.ok(!has(panel, 'not answering'));
  assert.equal(mark.textContent, '1.2.4');
  assert.equal(banner.hidden, false, 'a completed install is visible without the sheet');
  assert.equal(bannerText.textContent, 'atm 1.2.4 (0123456789ab) live');
  assert.ok(has(panel, 'same as live') && !has(panel, 'data-do="updateask"'), 'what is live is not offered');
  assert.equal(timers.size, 0, 'the outcome ends the asking');

  // An update from elsewhere can be complete by the next read, without a running snapshot between.
  panel.open();
  const newer = 'atm 1.2.5 (89abcdef0123) live';
  calls.look[1].resolve({ ...status({ last: { commit: LIVE, line: newer, at: 6 } }), head: null });
  await settle();
  assert.equal(banner.hidden, false, 'tracking the first install must not hide a later completed outcome');
  assert.equal(bannerText.textContent, newer);
  assert.equal(timers.size, 0);
}

// 2. A definite refusal: the daemon's words, and main is read again.
for (const [words, http, refused] of [
  ['main has moved to 89abcdef0123 (another <i>thing</i>): look again', 409],
  ['this atmd cannot update itself', 403],
  ['cannot start the updater: Failed to connect to bus', 502, true],
  ['web request failed', 500],
]) {
  const { calls, banner, panel } = rig();
  const last = refused ? { commit: HEAD, line: 'atm 1.2.3 (0123456789ab) not installed', at: 7 } : null;
  panel.start();
  calls.status[0].resolve(status({ last }));
  await settle();
  if (last) panel.dismiss();
  panel.open();
  calls.look[0].resolve(candidate({ last }));
  await settle();
  panel.ask(); panel.confirm();
  calls.status[1].resolve(status({ last }));
  await settle();
  calls.install[0].reject(Object.assign(Error(words), { status: http, refused }));
  await settle();
  assert.ok(has(panel, `<p class="update-refused" role="alert">${esc(words)}</p>`));
  assert.ok(!has(panel, 'started'), 'nothing is said to have started');
  assert.equal(calls.look.length, 2, 'main is read again');
  calls.look[1].resolve(candidate({ last: last && { ...last, at: 8 }, head: { commit: LIVE, subject: 'another thing', ahead: 0 } }));
  await settle();
  assert.equal(banner.hidden, true, 'restoring a dismissed result does not replace a refusal');
  assert.ok(has(panel, esc(words)), 'the refusal stays until the owner looks again');
  assert.ok(has(panel, 'same as live') && !has(panel, 'data-do="updateask"'));
  assert.equal(timers.size, 0);
  panel.look();
  assert.ok(!has(panel, esc(words)));
}

// A POST whose reply was lost is not a refusal. Recover over status, even while the server restarts.
for (const started of [true, false]) {
  const { calls, banner, bannerText, panel, view } = rig();
  const line = 'atm 1.2.4 (0123456789ab) not installed';
  const last = { commit: HEAD, line, at: 12 };
  saved.clear();
  panel.start();
  calls.status[0].resolve(status({ last }));
  await settle();
  panel.dismiss();
  panel.open();
  calls.look[0].resolve(candidate({ last }));
  await settle();
  panel.ask(); panel.confirm();
  calls.status[1].resolve(status({ last }));
  await settle();
  view.open = false;
  calls.install[0].reject(new TypeError('Failed to fetch'));
  await settle();
  assert.equal(calls.look.length, 1, 'recovery does not fetch the candidate');
  fire();
  calls.status[2].reject(new TypeError('still restarting'));
  await settle();
  fire();
  calls.status[3].resolve(status({ last: { ...last, at: 13 } }));
  await settle();
  assert.equal(banner.hidden, true);
  assert.ok(has(panel, 'Checking whether the update started'), 'a rewritten legacy mtime does not settle the request');
  fire();
  if (started) {
    calls.status[4].resolve(status({ last: { ...last, at: 14, run_id: 'new-attempt' } }));
    await settle();
    assert.equal(banner.hidden, false);
    assert.equal(bannerText.textContent, line);
  } else {
    const now = Date.now, expired = now() + 200_000;
    Date.now = () => expired;
    try {
      calls.status[4].resolve(status({ last: { ...last, at: 15 } }));
      await settle();
    } finally { Date.now = now; }
    assert.ok(has(panel, 'Could not confirm that the update started'));
    assert.ok(!has(panel, 'data-do="updateask"'), 'another install needs a fresh look and tap');
  }
  assert.equal(calls.install.length, 1, 'the install POST is not repeated');
  assert.equal(calls.look.length, 1);
  assert.equal(timers.size, 0);
}

// A queued mark can precede a refusal. Even without the reply, the restored outcome is not new.
// An acknowledged install can also end with the same legacy result if an older updater wrote it.
for (const acknowledged of [false, true]) {
  const { calls, panel } = rig();
  const last = { commit: HEAD, line: 'atm (0123456789ab) not installed', at: 12,
    ...(acknowledged ? {} : { run_id: 'prior-attempt' }) };
  panel.start();
  calls.status[0].resolve(status({ last }));
  await settle();
  panel.open();
  calls.look[0].resolve(candidate({ last }));
  await settle();
  panel.ask(); panel.confirm();
  calls.status[1].resolve(status({ last }));
  await settle();
  if (acknowledged) calls.install[0].resolve({ commit: HEAD });
  else calls.install[0].reject(new TypeError('Failed to fetch'));
  await settle();
  fire();
  calls.status[2].resolve(status({ running: { commit: HEAD, step: acknowledged ? 'build' : 'queued' } }));
  await settle();
  assert.ok(has(panel, 'Installing 0123456789ab'));
  fire();
  calls.status[3].resolve(status({ last: { ...last, at: 13 } }));
  await settle();
  assert.equal(timers.size, 1, 'give a new result time to appear');
  if (!acknowledged) assert.ok(has(panel, 'Checking whether the update started'), 'queued is provisional');

  const now = Date.now, expired = now() + 200_000;
  Date.now = () => expired;
  try {
    fire();
    calls.status[4].reject(new TypeError('still restarting'));
    await settle();
    assert.equal(timers.size, 1, 'a transport failure is not an idle snapshot');
    fire();
    calls.status[5].resolve(status({ last: { ...last, at: 14 } }));
    await settle();
  } finally { Date.now = now; }
  assert.equal(timers.size, 0, 'a reachable idle status with only the prior result ends tracking');
  const what = acknowledged ? 'how the update ended' : 'that the update started';
  assert.ok(has(panel, `Could not confirm ${what}`) && !has(panel, 'data-do="updateask"'));
  assert.equal(calls.install.length, 1);
  assert.equal(calls.look.length, 1);
}

// 3. The updater that was started never comes: atmd says so in the end, and the commit can be tried again.
{
  const { calls, panel } = rig();
  panel.start();
  calls.status[0].resolve(status());
  await settle();
  panel.open();
  calls.look[0].resolve(candidate());
  await settle();
  panel.ask(); panel.confirm();
  calls.status[1].resolve(status());
  await settle();
  calls.install[0].resolve({});
  await settle();
  fire();
  calls.status[2].resolve(status({ running: { commit: HEAD, step: 'queued' } }));
  await settle();
  assert.ok(has(panel, 'Installing 0123456789ab: queued') && !has(panel, 'data-do="updateask"'));
  fire();
  const why = 'the updater did not start; its unit says why: journalctl --user -u atm-update';
  calls.status[3].resolve(status({ last: { commit: HEAD, line: 'atm (0123456789ab) update interrupted', reason: why, log: '/l', at: 3 } }));
  await settle();
  assert.ok(has(panel, `<dt>Last</dt><dd>atm (0123456789ab) update interrupted<br>${why}<br>`));
  assert.ok(has(panel, 'data-do="updateask"'), 'it can be tried again');
  assert.equal(timers.size, 0);
}

// 4. An update is at work when the sheet opens: its step, no button, and the page follows it to the end.
{
  const { calls, panel } = rig();
  panel.start();
  calls.status[0].resolve(status({ running: { commit: HEAD, step: 'checks' } }));
  await settle();
  assert.equal(timers.size, 1);
  panel.open();
  calls.look[0].resolve({ ...status({ running: { commit: HEAD, step: 'checks' } }), head: null });
  await settle();
  assert.ok(has(panel, 'Installing 0123456789ab: checks') && !has(panel, 'data-do="updateask"'));
  fire();
  calls.status[1].resolve(status({ last: { commit: HEAD, line: 'atm 1.2.4 (0123456789ab) rolled back', reason: 'it did not come up', log: '/l', at: 9 } }));
  await settle();
  assert.ok(has(panel, 'atm 1.2.4 (0123456789ab) rolled back<br>it did not come up'));
  assert.equal(timers.size, 0);
}

// 5. A page freshly loaded after an update shows its result without opening the sheet.
{
  const { calls, banner, bannerText, panel } = rig({ open: false });
  panel.start();
  const line = 'atm (0123456789ab) not installed';
  const last = { commit: HEAD, line, reason: 'build failed', log: '/l', at: 9, run_id: 'first-attempt' };
  calls.status[0].resolve(status({ last }));
  await settle();
  assert.equal(banner.hidden, false);
  assert.equal(bannerText.textContent, line);
  assert.equal(timers.size, 0);
  panel.dismiss();
  assert.equal(banner.hidden, true, 'the owner can dismiss the result');
  const reloaded = rig({ open: false });
  reloaded.panel.start();
  reloaded.calls.status[0].resolve(status({ last: { ...last, at: 10 } }));
  await settle();
  assert.equal(reloaded.banner.hidden, true, 'this browser remembers the dismissed result across reloads');
  reloaded.panel.open();
  reloaded.calls.look[0].resolve({ ...status({ running: { commit: HEAD, step: 'build' } }), head: null });
  await settle();
  fire();
  reloaded.calls.status[1].resolve(status({ last: { ...last, at: 11 } }));
  await settle();
  assert.equal(reloaded.banner.hidden, true, 'observing a running status does not erase dismissal');
  reloaded.panel.clear();
  const different = rig({ open: false });
  different.panel.start();
  different.calls.status[0].resolve(status({ last: { ...last, run_id: 'same-result-another-attempt' } }));
  await settle();
  assert.equal(different.banner.hidden, false, 'an identical result from another attempt is not dismissed');
  different.panel.clear();
  panel.open();
  calls.look[0].resolve(candidate({ last: { ...last, at: 10 } }));
  await settle();
  assert.equal(banner.hidden, true, 'reading the same outcome does not undo dismissal');
  assert.ok(has(panel, line), 'the result still exists in the sheet');
  panel.ask(); panel.confirm();
  calls.status[1].resolve(status({ last: { ...last, at: 10 } }));
  await settle();
  calls.install[0].resolve({ commit: HEAD });
  await settle();
  fire();
  calls.status[2].resolve(status({ last: { ...last, at: 11, run_id: 'local-retry' } }));
  await settle();
  assert.equal(banner.hidden, false, 'a retry can report the same line again');
  panel.clear();
  assert.equal(banner.hidden, true);
  assert.equal(bannerText.textContent, '');
}
for (const code of [401, 403]) {
  const { calls, mark, banner, bannerText, panel } = rig();
  panel.start();
  calls.status[0].reject(Object.assign(Error('only the owner can update atm'), { status: code }));
  await settle();
  assert.equal(mark.hidden, true);
  assert.equal(mark.textContent, '');
  assert.equal(banner.hidden, true);
  assert.equal(bannerText.textContent, '');
}
{
  const { calls, mark, bannerText, panel } = rig({ open: false });
  panel.start();
  calls.status[0].reject(new TypeError('Failed to fetch'));
  await settle();
  assert.equal(mark.hidden, false, 'a failed read can be tried again');
  assert.equal(mark.textContent, '!');
  fire();
  const line = 'atm 1.2.4 (0123456789ab) live';
  calls.status[1].resolve(status({ last: { commit: HEAD, line, reason: null, log: '/l', at: 9 } }));
  await settle();
  assert.equal(bannerText.textContent, line, 'even a reload during the restart sees the result');
  panel.clear();
  assert.equal(mark.hidden, true);
}
"#,
        &[&assets_dir.join("update.js")],
    );
}

#[test]
fn push_worker_and_switch_are_served_under_same_origin_csp() {
    let h = Http::new();
    for path in ["/sw.js", "/push.js"] {
        let reply = h.raw("GET", path, HOST, LOGIN, "");
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(reply.contains("Content-Type: text/javascript; charset=utf-8"));
        assert!(reply.contains("Cache-Control: no-store"));
        assert!(reply.contains("worker-src 'self'"));
    }
    let page = h.raw("GET", "/", HOST, LOGIN, "");
    assert!(page.contains("worker-src 'self'"));
    assert!(page.contains("data-do=\"push\" aria-label=\"Notifications\""));
}

#[test]
fn push_sheet_shows_five_states_and_asks_permission_only_from_turn_on() {
    if !node_available() {
        return;
    }
    let push = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets/push.js");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { pushPanel } = await import(pathToFileURL(process.argv[1]).href);
const endpoint = 'https://fcm.googleapis.com/fcm/send/made-up';
const keys = { p256dh: 'fixture', auth: 'fixture' };
const calls = [];
let fail, current = null;
const local = {
  endpoint, toJSON: () => ({ endpoint, keys }),
  async unsubscribe() { calls.push('browser off'); current = null; return true; },
};
const registration = { pushManager: {
  async getSubscription() { return current; },
  async subscribe(options) {
    calls.push('browser on');
    assert.equal(options.userVisibleOnly, true);
    assert.deepEqual([...options.applicationServerKey], [4, 255]);
    return current = local;
  },
} };
const serviceWorker = {
  async register(url) { assert.equal(url, '/sw.js'); },
  async getRegistration(url) { assert.equal(url, '/'); return registration; },
  ready: Promise.resolve(registration),
};
Object.defineProperty(globalThis, 'navigator', { value: { serviceWorker } });
globalThis.Notification = { permission: 'default', async requestPermission() { calls.push('permission'); return this.permission = 'granted'; } };
const make = () => pushPanel({
  key: async () => 'BP8',
  subscribe: async value => { calls.push(['save', value]); if (fail) throw fail; },
  unsubscribe: async value => { calls.push(['remove', value]); },
  changed() {}, closeIcon: 'x',
});
const check = (panel, message, button) => {
  const html = panel.markup();
  assert.ok(html.includes(message), `${message}: ${html}`);
  assert.deepEqual([...html.matchAll(/data-do="pushswitch"[^>]*>([^<]+)</g)].map(x => x[1]), button ? [button] : []);
};
let sheet = make();
await sheet.open();
check(sheet, 'Add this page to your home screen first (Share, then Add to Home Screen), then open it from there', null);
globalThis.PushManager = class {};
Notification.permission = 'denied';
sheet = make();
await sheet.open();
check(sheet, "Notifications are blocked for this page in the phone's settings", null);
Notification.permission = 'default';
sheet = make();
await sheet.open();
check(sheet, 'Notifications are off', 'Turn on');
const html = sheet.markup();
const privacy = html.indexOf("Notifications travel through your phone maker's push service (Apple or Google). It sees when one arrives, not what it says.");
assert.ok(privacy >= 0 && privacy < html.indexOf('Turn on'));
assert.deepEqual(calls, [], 'opening the sheet never asks permission or subscribes');
const enabling = sheet.toggle();
assert.deepEqual(calls, ['permission'], 'permission is asked directly from the tap');
await enabling;
check(sheet, 'Notifications are on for this device', 'Turn off');
assert.deepEqual(calls.splice(0), ['permission', 'browser on', ['save', { endpoint, keys }]]);
await sheet.toggle();
check(sheet, 'Notifications are off', 'Turn on');
assert.deepEqual(calls.splice(0), [['remove', { endpoint }], 'browser off']);
fail = Object.assign(new Error('push service address is not allowed'), { status: 400 });
await sheet.toggle();
check(sheet, 'The server refused this push service address', null);
assert.equal(current, null, 'a refused browser subscription is not left active');
fail = null;
await sheet.open();
await sheet.toggle();
assert.equal(current, local);
calls.length = 0;
sheet.clear();
assert.equal(current, local, 'a transient failure does not remove browser permission or subscription');
const retiring = sheet.retire();
await sheet.open();
await retiring;
assert.deepEqual(calls, ['browser off'], 'confirmed unpair retires the local subscription without prompting');
check(sheet, 'Notifications are off', 'Turn on');
"#,
        &[&push],
    );
}

#[test]
fn push_worker_shows_a_fallback_and_opens_the_conversation() {
    if !node_available() {
        return;
    }
    let sw = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets/sw.js");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const listeners = {}, shown = [], opened = [], focused = [], posted = [];
let windows = [];
globalThis.self = {
  location: { origin: 'https://desk.example.test' },
  addEventListener(kind, listener) { listeners[kind] = listener; },
  registration: { async showNotification(title, options) { shown.push({title, ...options}); } },
  clients: {
    async matchAll() { return windows; },
    async openWindow(url) { opened.push(url); },
  },
};
await import(pathToFileURL(process.argv[1]).href);
async function event(kind, fields) {
  let work;
  listeners[kind]({ ...fields, waitUntil(value) { work = value; } });
  assert.ok(work, `${kind} keeps the worker alive`);
  await work;
}
await event('push', { data: { json: () => ({ agent: 'reviewer' }) } });
assert.deepEqual(shown[0], { title: 'reviewer', body: 'New message', tag: 'reviewer', renotify: true,
  icon: '/icon-192.png', data: { agent: 'reviewer' } });
await event('push', { data: { json() { throw Error('unreadable'); } } });
assert.equal(shown[1].title, 'atm');
assert.equal(shown[1].body, 'New message');
let closed = 0;
const notification = { data: shown[0].data, close() { closed++; } };
await event('notificationclick', { notification });
assert.deepEqual(opened, ['https://desk.example.test/#/reviewer']);
windows = [{ url: 'https://desk.example.test/#/other', async focus() { focused.push(true); }, postMessage(value) { posted.push(value); } }];
await event('notificationclick', { notification });
assert.equal(closed, 2);
assert.equal(focused.length, 1);
assert.equal(opened.length, 1);
assert.deepEqual(posted, [{ type: 'push-open', agent: 'reviewer' }]);
"#,
        &[&sw],
    );
}

#[test]
fn notification_links_open_stopped_conversations_once() {
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { pathToFileURL } from 'node:url';

if (!globalThis.crypto) globalThis.crypto = webcrypto;
const appUrl = pathToFileURL(process.argv[1]);
const origin = 'https://desk.example.test';
const settle = () => new Promise(setImmediate);
const live = id => ({ id, state: 'idle', untaken: [] });
let run = 0;
async function mount(hash) {
  const find = selector => {
    if (selector === '.usage-sheet') return null;
    if (!nodes.has(selector)) nodes.set(selector, element());
    return nodes.get(selector);
  };
  const empty = { querySelector: () => null, querySelectorAll: () => [] };
  const element = () => ({ ...empty, dataset: {}, classList: { toggle() {} },
    addEventListener() {}, setAttribute() {}, remove() {}, blur() {},
    replaceChildren(content) { this.innerHTML = content?.html() ?? ''; },
  });
  const nodes = new Map(), frames = [], events = {}, worker = {}, entries = [];
  const reads = [];
  let at = -1, status;
  function setEntry(state, hash) {
    entries[at] = { state, hash };
    location.hash = hash;
  }
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: {
    serviceWorker: { addEventListener(kind, fn) { worker[kind] = fn; } },
  } });
  Object.assign(globalThis, {
    document: { body: { style: { setProperty() {} } }, querySelector: find, addEventListener() {}, createElement: () => {
      const template = {}; template.content = { ...empty, html: () => template.innerHTML }; return template;
    } },
    window: {}, innerWidth: 500, innerHeight: 800, matchMedia: query => ({ matches: query.includes('< 700px') }),
    addEventListener: (kind, fn) => { events[kind] = fn; }, setTimeout: () => 0, setInterval: () => 0,
    location: { origin, hash }, history: {
      get state() { return entries[at]?.state; },
      replaceState(state, unused, hash) { if (at < 0) at = 0; setEntry(state, hash); },
      pushState(state, unused, hash) { at++; setEntry(state, hash); entries.length = at + 1; },
      go(delta) { at += delta; location.hash = entries[at].hash; events.popstate(); },
    },
    requestAnimationFrame(fn) { return frames.push(fn); },
  });
  const emit = (stream, kind, data) => stream.enqueue(new TextEncoder().encode(`event: ${kind}\ndata: ${JSON.stringify(data)}\n\n`));
  globalThis.fetch = async path => {
    if (path === '/api/status') return { ok: true, body: new ReadableStream({ start(c) { status = c; } }) };
    if (path.startsWith('/api/history/')) {
      reads.push(path);
      const id = decodeURIComponent(path.split('/').at(-1).split('?')[0]);
      return { ok: true, body: new ReadableStream({ start(c) {
        emit(c, 'message', { id: 'm1', from: id, to: '@owner', at: 1000, html: 'Saved conversation' });
      } }) };
    }
    return { ok: true, json: async () => path === '/api/session' ? true : {} };
  };
  const flush = async () => { await settle(); for (const frame of frames.splice(0)) frame(); };
  await import(`${appUrl.href}?test=${++run}`);
  await flush();
  return { reads, find, flush,
    notice: agent => worker.message({ source: { scriptURL: `${origin}/sw.js` }, data: { type: 'push-open', agent } }),
    status: async (...ids) => {
      emit(status, 'status', { me: '@owner', agents: ids.map(live), groups: [{ ids }], working: 0 });
      await flush();
    },
  };
}
function expectStopped(page, id) {
  assert.equal(location.hash, `#/${id}`);
  assert.equal(page.find('#app').dataset.screen, 'talk');
  assert.match(page.find('#talk-head').innerHTML, new RegExp(`<h1>${id}</h1>`));
  assert.match(page.find('#status').innerHTML, /stopped$/);
  assert.match(page.find('#msgs').innerHTML, /Saved conversation/);
  assert.ok(page.reads.includes(`/api/history/${id}?last=50`));
}

const cold = await mount('#/stopped'); // The worker's openWindow URL.
assert.deepEqual(cold.reads, [], 'do not decide before the first snapshot');
await cold.status('running');
expectStopped(cold, 'stopped');
await cold.status('running', 'stopped');
assert.match(cold.find('#status').innerHTML, /idle$/, 'the normal live update replaces the stopped entry');
history.go(-1);
await cold.status('running', 'stopped');
assert.equal(location.hash, '#/', 'a consumed initial link does not re-open');
assert.deepEqual(cold.reads, ['/api/history/stopped?last=50']);

const open = await mount('#/running');
await open.status('running');
open.notice('stopped'); // The worker's focused-tab message; no further status needed.
await open.flush();
expectStopped(open, 'stopped');
open.notice('<bad>');
await open.flush();
assert.equal(location.hash, '#/');
assert.equal(open.find('#app').dataset.screen, 'agents');
await open.status('running');
assert.deepEqual(open.reads, ['/api/history/running?last=50', '/api/history/stopped?last=50']);

const early = await mount('#/');
early.notice('stopped');
await early.flush();
assert.deepEqual(early.reads, [], 'worker message waits for the first snapshot too');
await early.status('running');
expectStopped(early, 'stopped');

const malformed = await mount('#/%3Cbad%3E');
await malformed.status('running');
assert.equal(location.hash, '#/');
assert.equal(malformed.find('#app').dataset.screen, 'agents');
assert.deepEqual(malformed.reads, []);
"#,
        &[&assets_dir.join("app.js")],
    );
}

#[test]
fn crossing_messages_sit_under_the_day_they_arrived() {
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { pathToFileURL } from 'node:url';

const empty = { querySelector: () => null, querySelectorAll: () => [] };
const node = () => ({ ...empty, dataset: {}, classList: { toggle() {} },
  addEventListener() {}, setAttribute() {}, remove() {}, blur() {},
  replaceChildren(content) { this.innerHTML = content?.html() ?? ''; },
});
const nodes = new Map();
const find = selector => {
  if (selector === '.usage-sheet') return null;
  if (!nodes.has(selector)) nodes.set(selector, node());
  return nodes.get(selector);
};
const frames = [];
if (!globalThis.crypto) globalThis.crypto = webcrypto;
Object.assign(globalThis, {
  document: { body: { style: { setProperty() {} } }, querySelector: find, addEventListener() {}, createElement: () => {
    const template = {}; template.content = { ...empty, html: () => template.innerHTML }; return template;
  } },
  window: {}, innerWidth: 900, innerHeight: 800, matchMedia: () => ({ matches: false }),
  addEventListener() {}, setTimeout: () => 0, setInterval: () => 0,
  history: { replaceState(state) { this.state = state; } }, location: { hash: '#/' },
  requestAnimationFrame(fn) { return frames.push(fn); },
});
const coder = { id: 'coder', state: 'idle', untaken: [] };
const status = { me: '@ada', agents: [coder], groups: [{ ids: ['coder'] }], working: 0 };
const arrived = Date.parse('2026-12-12T14:00:00Z'), sent = 42;
const historyRows = [
  { id: 'm1', from: '@ada', to: 'coder', at: arrived, sent_at: sent, html: 'local override' },
  { id: 'm2', from: 'reviewer@south', to: 'coder', at: arrived, sent_at: sent, html: 'remote',
    origin: { peer: 'south', store: '0123456789abcdef0123456789abcdef', number: 1 } },
];
const sse = (kind, rows) => ({ ok: true, body: new ReadableStream({ start(c) {
  c.enqueue(new TextEncoder().encode(rows.map(row => `event: ${kind}\ndata: ${JSON.stringify(row)}\n\n`).join('')));
} }) });
globalThis.fetch = async path => path === '/api/status' ? sse('status', [status]) :
  path.startsWith('/api/history/') ? sse('message', historyRows) : { ok: true, json: async () => true };
await import(pathToFileURL(process.argv[1]).href);
await new Promise(setImmediate);
for (const frame of frames.splice(0)) frame();
assert.ok(!find('#pair-status').textContent, find('#pair-status').textContent);
const html = find('#msgs').innerHTML;
const day = ms => new Date(ms).toLocaleDateString('en-GB', { weekday: 'short', day: 'numeric', month: 'short' });
assert.deepEqual([...html.matchAll(/class="day">([^<]+)<\/div>[\s\S]*?data-msg="(m\d+)"/g)].map(m => m.slice(1)),
  [[day(sent), 'm1'], [day(arrived), 'm2']]);
"#,
        &[&assets_dir.join("app.js")],
    );
}

#[test]
fn sheets_keep_keyboard_focus_until_they_close() {
    if !node_available() {
        return;
    }
    let assets_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/web/assets");
    run_node_module(
        r#"
import assert from 'node:assert/strict';
import { webcrypto } from 'node:crypto';
import { pathToFileURL } from 'node:url';

// Only model the parts of the DOM involved in this interaction. Load the real app so its
// delegated click handler, global key handler, and usage rerenders all take part.
function element(action) {
  return {
    dataset: { do: action }, listeners: {}, classList: { toggle() {}, contains() { return false; } },
    content: { querySelector: () => null, querySelectorAll: () => [] }, querySelectorAll: () => [],
    addEventListener(kind, fn) { this.listeners[kind] = fn; },
    setAttribute() {}, replaceChildren() {}, remove() {}, blur() {},
    focus() { document.activeElement = this; },
    closest(selector) { return selector === '[data-do]' && action ? this : null; },
  };
}
const nodes = new Map([['#usage-meter', element('usage')], ['#update-mark', element('update')], ['#push-bell', element('push')]]);
let dialog;
function find(selector) {
  if (selector === '.usage-sheet') return dialog;
  if (!nodes.has(selector)) nodes.set(selector, element());
  return nodes.get(selector);
}
Object.defineProperty(find('#sheet'), 'innerHTML', { set(html) {
  if (dialog?.contains(document.activeElement)) document.activeElement = document.body;
  if (!html.includes('usage-sheet')) { dialog = null; return; }
  const buttons = [...html.matchAll(/<button[^>]*data-do="(\w+)"/g)].map(([, action]) => element(action));
  dialog = {
    actions: buttons.map(button => button.dataset.do),
    scrollTop: 0,
    contains: node => buttons.includes(node),
    querySelectorAll: selector => selector === 'button' ? buttons : [],
  };
} });
const events = {}, polls = new Map();
let timerIds = 0;
if (!globalThis.crypto) globalThis.crypto = webcrypto;
Object.assign(globalThis, {
  document: { body: element(), querySelector: find, createElement: element, addEventListener() {}, hidden: false },
  window: {}, innerWidth: 900, innerHeight: 800,
  addEventListener: (kind, fn) => { events[kind] = fn; },
  matchMedia: () => ({ matches: false }), requestAnimationFrame: () => 1,
  setTimeout: (fn, ms) => { if (ms === 3000) polls.set(++timerIds, fn); return ms === 3000 ? timerIds : 0; },
  clearTimeout: id => polls.delete(id), setInterval: () => 0,
  history: { replaceState(state) { this.state = state; } }, location: { hash: '#/' },
});
const usage = { at: Date.now(), rows: [{ harness: 'fixture', login: 'default', used_percent: 42 }] };
const HEAD = '0123456789abcdef0123456789abcdef01234567';
const live = { version: '1.2.3', commit: '89abcdef0123456789abcdef0123456789abcdef', running: null };
live.last = { commit: live.commit, line: 'atm 1.2.3 (89abcdef0123) live', at: 3 };
const answers = { '/api/usage': usage, '/api/update/status': live, '/api/update': { ...live, head: { commit: HEAD, subject: 'one thing', ahead: 1 } } };
const posts = [];
let installBody, replyStatus, candidateReads = 0, statusReads = 0, restarting = false;
globalThis.fetch = (path, options) => {
  if (options?.method === 'POST') posts.push([path, options.body]);
  if (path === '/api/update/install') {
    restarting = true;
    return Promise.resolve({ ok: replyStatus === 200, status: replyStatus, json: () => new Promise((resolve, reject) => {
      installBody = { resolve, reject };
    }) });
  }
  if (path === '/api/update') {
    candidateReads++;
    if (restarting) return Promise.reject(new TypeError('still restarting'));
  }
  if (path === '/api/update/status') statusReads++;
  return path === '/api/status' ? new Promise(() => {}) : Promise.resolve({ ok: true, json: async () => answers[path] ?? true });
};
await import(pathToFileURL(process.argv[1]).href);
const settle = () => new Promise(setImmediate);
await settle();
const meter = find('#usage-meter');
assert.equal(meter.hidden, false, `paired app shows the usage meter: ${find('#pair-status').textContent ?? ''}`);
const click = target => find('#app').listeners.click({ target });
const active = () => document.activeElement.dataset.do;
function key(key, shiftKey = false) {
  let prevented = false;
  events.keydown({ key, shiftKey, target: document.activeElement, preventDefault() { prevented = true; } });
  return prevented;
}

meter.focus();
click(meter);
assert.deepEqual(dialog.actions, ['close', 'refreshusage']);
assert.equal(active(), 'close', 'open moves focus from the meter into the sheet');
assert.equal(key('Tab', true), true);
assert.equal(active(), 'refreshusage', 'Shift+Tab wraps from the first control to the last');
assert.equal(key('Tab'), true);
assert.equal(active(), 'close', 'Tab wraps from the last control to the first');
key('Tab');
assert.equal(active(), 'refreshusage', 'Tab advances within the sheet');
const refresh = document.activeElement;
dialog.scrollTop = 12;
click(refresh);
await settle();
assert.notEqual(document.activeElement, refresh, 'refresh replaces the button');
assert.equal(active(), 'refreshusage', 'refresh keeps focus on the corresponding button');
assert.equal(dialog.scrollTop, 12);
key('Escape');
assert.equal(dialog, null);
assert.equal(document.activeElement, meter, 'Escape restores focus to the meter');

click(meter);
assert.equal(active(), 'close');
click(document.activeElement);
assert.equal(dialog, null);
assert.equal(document.activeElement, meter, 'Close restores focus to the meter');

// The notification sheet shares the focus behavior even if this browser cannot receive push.
const bell = find('#push-bell');
bell.focus();
click(bell);
await settle();
assert.deepEqual(dialog.actions, ['close']);
assert.equal(active(), 'close');
assert.equal(key('Tab'), true);
assert.equal(active(), 'close');
key('Escape');
assert.equal(dialog, null);
assert.equal(document.activeElement, bell);

// The update sheet is held the same way, and its two taps send the commit that was shown.
const mark = find('#update-mark');
assert.equal(mark.hidden, false);
assert.equal(mark.textContent, '1.2.3');
assert.equal(find('#update-result-line').textContent, live.last.line);
assert.equal(find('#update-result').hidden, false);
find('#update-result-dismiss').listeners.click();
assert.equal(find('#update-result').hidden, true);
mark.focus();
click(mark);
assert.equal(active(), 'close', 'open moves focus from the mark into the sheet');
await settle();
assert.deepEqual(dialog.actions, ['close', 'updateask', 'updatelook']);
assert.equal(active(), 'close');
key('Tab');
assert.equal(active(), 'updateask');
click(document.activeElement);
assert.deepEqual(dialog.actions, ['close', 'updatecancel', 'updateinstall', 'updatelook']);
assert.equal(active(), 'close', 'the pressed button is gone: the focus stays in the sheet');
assert.deepEqual(posts, [], 'one tap sends nothing');
key('Tab');
key('Tab');
assert.equal(active(), 'updateinstall');
assert.equal(key('Tab'), true);
assert.equal(key('Tab'), true);
assert.equal(active(), 'close', 'Tab wraps within the sheet');
key('Tab', true);
key('Tab', true);
assert.equal(active(), 'updateinstall');

// An unreadable reply after dispatch is not a definite refusal, whatever the HTTP status.
for (const [index, http] of [200, 500, 403].entries()) {
  if (index > 0) {
    restarting = false;
    click(mark);
    await settle();
    click(dialog.querySelectorAll('button').find(button => button.dataset.do === 'updateask'));
  }
  replyStatus = http;
  click(dialog.querySelectorAll('button').find(button => button.dataset.do === 'updateinstall'));
  await settle();
  assert.deepEqual(posts.at(-1), ['/api/update/install', JSON.stringify({ commit: HEAD })]);
  key('Escape');
  assert.equal(dialog, null);
  assert.equal(document.activeElement, mark, 'Escape restores focus to the mark, not to the usage meter');

  if (http === 403) installBody.resolve({}); // No refusal reason in otherwise valid JSON either.
  else installBody.reject(new SyntaxError('Unexpected end of JSON input'));
  await settle();
  assert.equal(polls.size, 1, `unreadable ${http} schedules a status poll`);
  assert.equal(candidateReads, index + 1, 'ambiguous install does not request a fresh candidate');
  const [[id, poll]] = polls;
  polls.delete(id);
  const ended = { commit: HEAD, line: 'atm 1.2.4 (0123456789ab) not installed', run_id: `attempt-${index}` };
  answers['/api/update/status'] = { ...live, last: ended };
  poll();
  await settle();
  assert.equal(statusReads, 1 + 2 * (index + 1), 'initial status, plus baseline and recovery for each attempt');
  assert.equal(posts.length, index + 1, 'recovery does not repeat the install');
  assert.equal(find('#update-result-line').textContent, ended.line);
  assert.equal(find('#update-result').hidden, false);
  assert.equal(polls.size, 0, 'the result ends polling');
}
"#,
        &[&assets_dir.join("app.js")],
    );
}

#[test]
fn pairing_public_url_needs_a_dedicated_name_even_on_another_port() {
    for (name, expected) in [
        ("127.0.0.1", Some("loopback IP")),
        ("localhost", Some("not localhost")),
        ("LOCALHOST", Some("not localhost")),
        ("atm-web-demo.localhost", None),
    ] {
        let config: Config = toml::from_str(&format!(
            "port = 0\npublic_url = 'https://{name}:12345'\nlogin = 'owner@example.test'"
        ))
        .unwrap();
        match expected {
            Some(error) => assert!(config.policy(80).err().unwrap().contains(error)),
            None => assert!(config
                .policy(80)
                .unwrap()
                .is_public(Some("atm-web-demo.localhost:12345"))),
        }
    }
}

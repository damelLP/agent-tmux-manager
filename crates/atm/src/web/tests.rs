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
    assert!(page.lines().any(|line| line == "Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' blob:; connect-src 'self'; manifest-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'; frame-src 'self'"));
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
    let route = "/api/files/m1?path=%2Fdemo%2Fr%C3%A9sum%C3%A9+%26%2B.html";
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
                json!({"id":"m1","path":"/demo/résumé &+.html"})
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

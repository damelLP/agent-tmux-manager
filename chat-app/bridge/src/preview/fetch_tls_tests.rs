#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::tests::unexpected_tls_eof;
use openssl::{
    asn1::Asn1Time,
    bn::BigNum,
    ec::{EcGroup, EcKey},
    hash::MessageDigest,
    nid::Nid,
    pkey::PKey,
    ssl::{SslAcceptor, SslMethod},
    x509::{extension::SubjectAlternativeName, X509NameBuilder, X509},
};
use std::{
    future::pending,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::SocketAddr,
    os::unix::process::ExitStatusExt,
    process::ExitStatus,
};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time::timeout};

const HOST: &str = "preview.example.invalid";
const URL: &str = "https://PREVIEW.example.invalid:443/sample?private=sample";
const HTML: &[u8] = b"<head><title>Fixture</title></head>";
const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n";
const TMO: Duration = Duration::from_secs(30);

fn tls_fixture() -> (tempfile::TempDir, SslAcceptor) {
    let dir = tempfile::tempdir().unwrap();
    let key = PKey::from_ec_key(
        EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap(),
    )
    .unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", HOST).unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap())
        .unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    cert.set_pubkey(&key).unwrap();
    let san = SubjectAlternativeName::new()
        .dns(HOST)
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(san).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let cert = cert.build();
    std::fs::write(dir.path().join("ca.pem"), cert.to_pem().unwrap()).unwrap();
    let mut tls = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
    tls.set_certificate(&cert).unwrap();
    tls.set_private_key(&key).unwrap();
    (dir, tls.build())
}

fn hung_up(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
    )
}

struct Site {
    _ca: tempfile::TempDir,
    command: Command,
    observed: oneshot::Receiver<String>,
    worker: JoinHandle<()>,
}

// Synthetic: the fixture sends exactly this reply, or holds the socket until curl closes it.
async fn site(url: &Url, ip: IpAddr, response: Vec<u8>, hold: bool) -> Site {
    assert!(ip.is_loopback());
    assert!(!guard::public(ip));
    let (ca, tls) = tls_fixture();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen, observed) = oneshot::channel();
    let worker = tokio::spawn(async move {
        let raw = listener.accept().await.unwrap().0.into_std().unwrap();
        raw.set_nonblocking(false).unwrap();
        tokio::task::spawn_blocking(move || {
            raw.set_read_timeout(Some(TMO)).unwrap();
            raw.set_write_timeout(Some(TMO)).unwrap();
            let mut connection = BufReader::new(tls.accept(raw).unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(connection.read_line(&mut line).unwrap(), 0);
                request.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            if let Err(error) = connection.get_mut().write_all(&response) {
                assert!(hung_up(&error), "fixture write: {error:?}");
            }
            seen.send(request).unwrap();
            if hold {
                match connection.read(&mut [0]) {
                    Ok(0) => (),
                    Err(e) if hung_up(&e) || unexpected_tls_eof(&e) => (),
                    result => panic!("curl did not close the socket: {result:?}"),
                }
            }
        })
        .await
        .unwrap();
    });
    let mut command = curl(url.host(), ip);
    command
        .args([
            "--connect-to",
            &format!("{HOST}:443:{HOST}:{port}"),
            "--resolve",
            &resolve_arg(url.host(), port, ip),
            // Guard deadlines are injected in tests; these real curl bounds are hang guards only.
            "--connect-timeout",
            "30",
            "--max-time",
            "60",
        ])
        .arg("--cacert")
        .arg(ca.path().join("ca.pem"));
    Site {
        _ca: ca,
        command,
        observed,
        worker,
    }
}

fn url() -> Url {
    Url::parse(URL, "chat.example.invalid").unwrap()
}

#[tokio::test]
async fn untrusted_certificate_never_gets_the_http_request() {
    let url = url();
    let ip = "127.0.0.1".parse().unwrap();
    let (_ca, tls) = tls_fixture();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut command = curl(url.host(), ip);
    command.args([
        "--connect-to",
        &format!("{HOST}:443:{HOST}:{port}"),
        "--resolve",
        &resolve_arg(url.host(), port, ip),
        "--connect-timeout",
        "30",
        "--max-time",
        "60",
    ]);
    let (mut child, headers) = spawn(command).unwrap();
    timeout(TMO, async {
        let serve = async {
            let raw = listener.accept().await.unwrap().0.into_std().unwrap();
            raw.set_nonblocking(false).unwrap();
            raw.set_read_timeout(Some(TMO)).unwrap();
            tokio::task::spawn_blocking(move || {
                // A server-side TLS 1.3 handshake can finish before the client alerts.
                let Ok(mut tls) = tls.accept(raw) else {
                    return false;
                };
                tls.read(&mut [0]).is_ok_and(|n| n != 0)
            })
            .await
            .unwrap()
        };
        let (reply, request_started) =
            tokio::join!(transfer(&mut child, headers, &url, pending()), serve);
        assert!(
            !request_started,
            "curl sent HTTP without trusting the fixture certificate"
        );
        assert!(reply.is_none());
        let status = reaped(&mut child);
        assert!(!status.success(), "{status}");
    })
    .await
    .unwrap();
}

async fn transfer(
    child: &mut Child,
    headers: ChildStdout,
    url: &Url,
    expire: impl Future<Output = ()>,
) -> Option<Reply> {
    let (answer, read) = oneshot::channel();
    super::transfer(child, headers, url, expire, (), answer).await;
    read.await.unwrap()
}

fn reaped(child: &mut Child) -> ExitStatus {
    // Check before try_wait, which could otherwise be the thing that reaps it.
    assert_eq!(child.id(), None);
    child.try_wait().unwrap().unwrap()
}

async fn get(ip: IpAddr, response: Vec<u8>, hold: bool) -> (Option<Reply>, ExitStatus, String) {
    let url = url();
    let Site {
        _ca,
        command,
        observed,
        worker,
    } = site(&url, ip, response, hold).await;
    let (mut child, headers) = spawn(command).unwrap();
    timeout(TMO, async {
        let reply = transfer(&mut child, headers, &url, pending()).await;
        let exit = reaped(&mut child);
        let request = observed.await.unwrap();
        worker.await.unwrap();
        (reply, exit, request)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn curl_connects_to_pinned_ipv4_and_ipv6_with_only_preview_headers() {
    for address in ["127.0.0.1", "::1"] {
        let ip = address.parse().unwrap();
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n",
            HTML.len()
        );
        let (reply, status, request) = get(ip, [headers.as_bytes(), HTML].concat(), false).await;
        assert!(status.success(), "{address}: {status}");
        let reply = reply.unwrap();
        assert_eq!(reply.peer, ip);
        assert!(matches!(reply.body, Body::Html(bytes, Media::Html) if bytes == HTML));
        assert!(request.starts_with("GET /sample?private=sample HTTP/1.1\r\n"));
        let headers: Vec<_> = request
            .lines()
            .skip(1)
            .filter(|line| !line.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        assert_eq!(headers.len(), 3, "{headers:?}");
        assert!(headers.contains(&format!("host: {HOST}")), "{headers:?}");
        assert!(headers.contains(&"user-agent: atm-link-preview/1".into()));
        assert!(headers.contains(&"accept: text/html".into()));
    }
}

#[tokio::test]
async fn xhtml_but_not_html_has_empty_script_and_style_elements() {
    // Synthetic: a valid XHTML guide with empty elements; the real media header selects the grammar.
    for (media, expected) in [
        ("application/xhtml+xml", Some("Reader Guide")),
        ("text/html", None),
    ] {
        let html = br#"<html xmlns="http://www.w3.org/1999/xhtml"><head><script src="static.js"/><style /><title>Reader Guide</title></head><body/></html>"#;
        let h = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {media}; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            html.len()
        );
        let (reply, status, _) = get(
            "127.0.0.1".parse().unwrap(),
            [h.as_bytes(), html].concat(),
            false,
        )
        .await;
        assert!(status.success());
        let Body::Html(bytes, kind) = reply.unwrap().body else {
            panic!("expected page body")
        };
        assert_eq!(bytes.ends_with(b"</head>"), expected.is_some());
        assert_eq!(
            page::scan(&bytes, HOST, kind).map(|p| p.title).as_deref(),
            expected
        );
    }
}

#[tokio::test]
async fn curl_returns_302_and_location_without_following() {
    let ip = "127.0.0.1".parse().unwrap();
    let reply = b"HTTP/1.1 302 Found\r\nLocation: https://preview.example.invalid/next\r\nContent-Length: 0\r\n\r\n";
    let (reply, status, _) = get(ip, reply.to_vec(), false).await;
    assert!(status.success());
    let reply = reply.unwrap();
    assert_eq!(reply.peer, ip);
    assert!(
        matches!(reply.body, Body::Redirect(location) if location == "https://preview.example.invalid/next")
    );
}

#[tokio::test]
async fn curl_keeps_trailers_out_of_the_body_and_peer_report() {
    // Synthetic: a valid chunked body with a separate HTTP trailer containing markup.
    let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\nTrailer: X-Title\r\n\r\n4\r\nbody\r\n0\r\nX-Title: <title>Not body</title>\r\n\r\n";
    let ip = "127.0.0.1".parse().unwrap();
    let (reply, status, _) = get(ip, response.to_vec(), false).await;
    assert!(status.success(), "{status}");
    let reply = reply.unwrap();
    assert_eq!(reply.peer, ip);
    assert!(matches!(reply.body, Body::Html(bytes, Media::Html) if bytes == b"body"));
}

#[tokio::test]
async fn pdf_drops_the_child_without_waiting_for_a_body_byte() {
    let headers = b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 16\r\n\r\n";
    let (reply, status, _) = get("127.0.0.1".parse().unwrap(), headers.to_vec(), true).await;
    assert!(reply.is_none());
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

#[tokio::test]
async fn unknown_length_html_stops_at_256_kib_and_is_reaped() {
    let mut response = OK.to_vec();
    response.resize(OK.len() + 1024 * 1024, b'x');
    let (reply, status, _) = get("127.0.0.1".parse().unwrap(), response, false).await;
    // Modern curl caps its own download (63); older curl may hit the closed pipe (23).
    assert!(matches!(status.code(), Some(23 | 63)), "{status}");
    assert!(
        matches!(reply.unwrap().body, Body::Html(bytes, Media::Html) if bytes.len() == 262_144)
    );
}

#[tokio::test]
async fn trailers_over_the_header_budget_discard_the_reply() {
    // Synthetic: many individually small trailers cross the aggregate header budget.
    let prefix = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n0\r\n";
    for (count, accepted) in [(100, true), (200, false)] {
        let mut response = prefix.to_vec();
        let trailer = format!("X-Padding: {}\r\n", "x".repeat(100));
        response.extend_from_slice(trailer.repeat(count).as_bytes());
        response.extend_from_slice(b"\r\n");
        let (reply, _, _) = get("127.0.0.1".parse().unwrap(), response, false).await;
        assert_eq!(reply.is_some(), accepted, "{count} trailers");
    }
}

async fn expire_while_held(response: Vec<u8>) {
    let url = url();
    let Site {
        _ca,
        command,
        observed,
        worker,
    } = site(&url, "127.0.0.1".parse().unwrap(), response, true).await;
    let (mut child, headers) = spawn(command).unwrap();
    let (expire, deadline) = oneshot::channel();
    timeout(TMO, async {
        let proof = async {
            // The site received the GET and sent its complete reply prefix, then held the socket open.
            assert!(observed
                .await
                .unwrap()
                .starts_with("GET /sample?private=sample HTTP/"));
            expire.send(()).unwrap();
        };
        let expired = async { deadline.await.unwrap() };
        let (reply, ()) = tokio::join!(transfer(&mut child, headers, &url, expired), proof);
        assert!(reply.is_none());
        assert_eq!(reaped(&mut child).signal(), Some(libc::SIGKILL));
        worker.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn never_answering_site_is_killed_and_reaped_at_injected_deadline() {
    expire_while_held(Vec::new()).await;
}

#[tokio::test]
async fn site_stalled_after_head_is_killed_and_reaped_without_a_card() {
    expire_while_held([OK, HTML].concat()).await;
}

#[tokio::test]
async fn complete_head_closes_the_read_before_end_of_body() {
    // A real asynchronous pipe with enough bytes for the head, no EOF and no more bytes.
    use tokio::io::AsyncWriteExt;
    let (mut writer, reader) = tokio::io::duplex(4096);
    writer.write_all(HTML).await.unwrap();
    let response = timeout(TMO, read_body(reader, Media::Html)).await.unwrap();
    assert!(matches!(response, Ok((Body::Html(head, Media::Html), true)) if head == HTML));
    assert_eq!(
        writer.write_all(b"body").await.unwrap_err().kind(),
        ErrorKind::BrokenPipe
    );
}

#[tokio::test]
async fn header_budget_covers_interim_headers_and_no_body_bytes() {
    const INTERIM: &[u8] = b"HTTP/1.1 103 Early Hints\r\n\r\n";
    const PREFIX: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/xhtml+xml; charset=utf-8\r\nX-Padding: ";
    for extra in [0, 1] {
        let mut response = [INTERIM, PREFIX].concat();
        response.resize(16 * 1024 + extra - 4, b'a');
        response.extend_from_slice(b"\r\n\r\n");
        let found = read_head(response.as_slice()).await;
        if extra == 0 {
            assert!(matches!(found, Some((Head::Html(Media::Xhtml), 16384))));
        } else {
            assert!(found.is_none());
        }
    }
}

#[tokio::test]
async fn invalid_and_conflicting_response_headers_cannot_supply_metadata() {
    // Synthetic: duplicate content type, duplicate Location, invalid field and compressed content.
    for (status, headers) in [
        (
            "200 OK",
            "Content-Type: text/html\r\ncontent-type: application/pdf",
        ),
        (
            "200 OK",
            "Content-Type: text/html\r\nContent-Encoding: gzip",
        ),
        ("200 OK", "Content-Type: text/html\r\nBad Header: value"),
        (
            "302 Found",
            "Location: https://first.invalid/\r\nLocation: https://second.invalid/",
        ),
    ] {
        let response = format!("HTTP/1.1 {status}\r\n{headers}\r\n\r\n");
        assert!(read_head(response.as_bytes()).await.is_none(), "{headers}");
    }
    assert!(matches!(
        read_head(OK).await,
        Some((Head::Html(Media::Html), _))
    ));
}

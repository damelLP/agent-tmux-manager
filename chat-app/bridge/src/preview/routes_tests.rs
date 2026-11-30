#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::{
    http,
    preview::{page::Page, service::Previews, store::Store},
};
use axum::{http::HeaderValue, Extension};
use serde_json::{json, Value};
use std::{
    future::ready,
    net::SocketAddr,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;

// Synthetic: the fixture owner, origin, links and fetched page never leave the test bridge.
const OWNER: &str = "owner@example.invalid";
const ORIGIN: &str = "https://chat.fixture.invalid:8443";
const HOST: &str = "chat.fixture.invalid";
const URL: &str = "https://page.fixture.invalid/one";
const NEXT: &str = "https://page.fixture.invalid/two";
const GUARD: Duration = Duration::from_secs(30);
const HEADERS: &[(&str, &str)] = &[
    ("tailscale-user-login", OWNER),
    ("origin", ORIGIN),
    ("content-type", "application/json"),
    ("sec-fetch-site", "same-origin"),
];

struct Server(SocketAddr, JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.1.abort();
    }
}

impl Server {
    async fn start(root: &Path, previews: Option<Option<Arc<Previews>>>) -> Self {
        let mut app = http::router(http::AppState {
            login: HeaderValue::from_static(OWNER),
            origin: HeaderValue::from_static(ORIGIN),
            assets: Default::default(),
            socket: root.join("never-used.sock"),
            stop: CancellationToken::new(),
        });
        if let Some(previews) = previews {
            app = app.layer(Extension(previews));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        Self(
            addr,
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        )
    }

    async fn close(mut self) {
        self.1.abort();
        let _ = (&mut self.1).await;
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Reply {
        timeout(GUARD, async {
            let mut req = format!("{method} {path} HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
            for (key, value) in headers { req.push_str(&format!("{key}: {value}\r\n")); }
            let mut socket = TcpStream::connect(self.0).await.unwrap();
            socket.write_all(format!("{req}\r\n{body}").as_bytes()).await.unwrap();
            let mut response = String::new();
            socket.read_to_string(&mut response).await.unwrap();
            let (head, content) = response.split_once("\r\n\r\n").unwrap();
            let status = head.lines().next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
            Reply(status, head.to_ascii_lowercase(), content.into())
        }).await.unwrap()
    }

    async fn post(&self, urls: &[&str]) -> Reply {
        self.request(
            "POST",
            PATH,
            HEADERS,
            &json!({"post":"m1","urls":urls}).to_string(),
        )
        .await
    }
}

struct Reply(u16, String, String);

impl Reply {
    fn json(&self, status: u16) -> Value {
        assert_eq!(self.0, status, "{}", self.2);
        self.private();
        assert!(
            self.1.contains("content-type: application/json"),
            "{}",
            self.1
        );
        serde_json::from_str(&self.2).unwrap()
    }

    fn private(&self) {
        assert!(self.1.contains("cache-control: no-store"), "{}", self.1);
        assert!(
            self.1.contains("x-content-type-options: nosniff"),
            "{}",
            self.1
        );
    }
}

async fn enabled(root: &Path, calls: Arc<AtomicUsize>) -> Server {
    let store = Store::prepare(root.join("previews"), vec![], OWNER.into(), HOST.into())
        .await
        .unwrap();
    let previews = Previews::new(
        store,
        HOST.into(),
        CancellationToken::new(),
        move |_, _, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            ready(Some(Page {
                title: "Fixture title".into(),
                site: "Fixture site".into(),
                description: Some("A description".into()),
                image: Some("https://never-fetch.invalid/some.png".into()),
            }))
        },
        Instant::now,
        |_| {},
    );
    Server::start(root, Some(Some(previews))).await
}

#[tokio::test]
async fn all_preview_routes_are_private_disabled_json_without_the_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let bridge = Server::start(tmp.path(), None).await;
    for (method, path) in [
        ("GET", "/preview?posts=m1"),
        ("POST", "/preview"),
        ("DELETE", "/preview?post=m1&u=x"),
        ("GET", "/preview/image?id=abc"),
    ] {
        // Bad inputs still hit the disabled feature gate first.
        let response = bridge
            .request(method, path, HEADERS, "not a JSON request")
            .await;
        assert_eq!(
            response.json(404),
            json!({"error":"disabled"}),
            "{method} {path}"
        );
    }
    assert!(!tmp.path().join("previews").exists());
}

#[tokio::test]
async fn identity_origin_and_site_checks_precede_all_preview_work() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = enabled(tmp.path(), calls.clone()).await;
    let body = json!({"post":"m1", "urls":[URL]}).to_string();
    for (method, path) in [
        ("GET", "/preview?posts=m1"),
        ("POST", PATH),
        (
            "DELETE",
            "/preview?post=m1&u=https%3A%2F%2Fpage.fixture.invalid%2Fone",
        ),
        ("GET", IMAGE),
    ] {
        let wrong = &[
            ("tailscale-user-login", "wrong@example.invalid"),
            ("origin", ORIGIN),
            ("content-type", "application/json"),
        ];
        assert_eq!(
            bridge.request(method, path, wrong, &body).await.json(403),
            json!({"error":"identity"})
        );
        for site in ["cross-site", "same-site"] {
            let mut h = HEADERS[..3].to_vec();
            h.push(("sec-fetch-site", site));
            assert_eq!(
                bridge.request(method, path, &h, &body).await.json(403),
                json!({"error":"site"})
            );
        }
        if method != "GET" {
            for wrong in [None, Some("https://wrong.invalid")] {
                let mut headers = vec![
                    ("tailscale-user-login", OWNER),
                    ("content-type", "application/json"),
                ];
                headers.extend(wrong.map(|s| ("origin", s)));
                assert_eq!(
                    bridge
                        .request(method, path, &headers, &body)
                        .await
                        .json(403),
                    json!({"error":"origin"})
                );
            }
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn preview_payload_and_post_id_limits_apply_at_the_http_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = enabled(tmp.path(), calls.clone()).await;
    let valid = r#"{"post":"m1","urls":[]}"#;
    for extra in [0, 1] {
        let body = format!("{valid}{}", " ".repeat(8192 + extra - valid.len()));
        let response = bridge.request("POST", PATH, HEADERS, &body).await;
        if extra == 0 {
            assert_eq!(response.json(200), json!({"cards":[]}));
        } else {
            assert_eq!(response.json(413), json!({"error":"size"}));
        }
    }
    bridge.post(&[URL; 4]).await.json(400);
    bridge
        .request("POST", PATH, HEADERS, r#"{"post":"../bad","urls":[]}"#)
        .await
        .json(400);
    for count in [50, 51] {
        let ids = (0..count)
            .map(|n| format!("m{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let request = bridge
            .request("GET", &format!("/preview?posts={ids}"), HEADERS, "")
            .await;
        if count == 50 {
            assert_eq!(request.json(200), json!({"posts":{}}));
        } else {
            request.json(400);
        }
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn reads_never_fetch_and_removed_card_stays_gone_through_restart_and_repost() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = enabled(tmp.path(), calls.clone()).await;
    assert_eq!(
        bridge
            .request("GET", "/preview?posts=m1,m2", HEADERS, "")
            .await
            .json(200),
        json!({"posts":{}})
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let response = bridge
        .post(&["http://plain.fixture.invalid/", URL, NEXT])
        .await
        .json(200);
    assert_eq!(response["cards"].as_array().unwrap().len(), 2);
    assert_eq!(response["cards"][0]["url"], URL);
    assert_eq!(response["cards"][0]["title"], "Fixture title");
    assert_eq!(response["cards"][0]["site"], "Fixture site");
    assert!(response["cards"][0].get("image").is_none());
    assert_eq!(response["cards"][0]["description"], "A description");
    assert!(response["cards"][0]["fetched_at"].is_u64());
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let read = bridge
        .request("GET", "/preview?posts=m1,m2", HEADERS, "")
        .await
        .json(200);
    assert_eq!(read, json!({"posts":{"m1":response["cards"]}}));
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let removed = bridge
        .request(
            "DELETE",
            "/preview?post=m1&u=https%3A%2F%2Fpage.fixture.invalid%2Fone",
            HEADERS,
            "",
        )
        .await;
    assert_eq!(removed.0, 204);
    removed.private();
    assert!(removed.2.is_empty());
    bridge.close().await;
    let bridge = enabled(tmp.path(), calls.clone()).await;
    let response = bridge.post(&[URL, NEXT]).await.json(200);
    assert_eq!(response["cards"].as_array().unwrap().len(), 1);
    assert_eq!(response["cards"][0]["url"], NEXT);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    bridge
        .request("GET", "/preview/image?id=abc", HEADERS, "")
        .await
        .json(404);
    assert_eq!(bridge.post(&[]).await.json(200), json!({"cards":[]}));
    assert_eq!(
        bridge
            .request("GET", "/preview?posts=m1", HEADERS, "")
            .await
            .json(200),
        json!({"posts":{}})
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

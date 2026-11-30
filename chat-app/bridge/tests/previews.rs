#![allow(clippy::unwrap_used, clippy::expect_used)]

#[allow(dead_code)]
mod support;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};
use support::{guard, Rig, ORIGIN, OWNER};

#[tokio::test]
async fn preview_flag_starts_a_private_store_and_keeps_refused_links_plain() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("previews");
        let bridge = rig.bridge_with(&rig.path("never-used.sock"), &[Path::new("--previews-dir"), &dir]).await;
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(dir.join(".previews.json")).unwrap().permissions().mode() & 0o777, 0o600);
        let (head, body) = bridge.http("GET", "/preview?posts=m1", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(body, r#"{"posts":{}}"#);
        // These all fail the pure URL guard; this test does not exercise production DNS.
        let urls = br#"{"post":"m1","urls":["https://127.0.0.1/","https://machine.ts.net/","https://chat.example.invalid/"]}"#;
        let (head, body) = bridge.file_http("POST", "/preview", &[("tailscale-user-login", OWNER), ("origin", ORIGIN), ("content-type", "application/json")], urls, true).await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(body, br#"{"cards":[]}"#);
        bridge.stop().await;
    }).await;
}

async fn bridge_at_origin(rig: &Rig, origin: &str) -> support::Bridge {
    let mut cmd = rig.child(env!("CARGO_BIN_EXE_atm-chat-bridge"));
    cmd.args(["--public-origin", origin])
        .stderr(fs::File::create(rig.path("startup.log")).unwrap());
    rig.bridge_command(
        &mut cmd,
        &rig.path("unused.sock"),
        &[Path::new("--previews-dir"), &rig.path("previews")],
    )
    .await
}

#[tokio::test]
async fn reopening_a_clean_preview_store_neither_rewrites_nor_logs_drops() {
    guard(async {
        let rig = Rig::new();
        bridge_at_origin(&rig, ORIGIN).await.stop().await;
        let file = rig.path("previews/.previews.json");
        let inode = fs::metadata(&file).unwrap().ino();
        let bytes = fs::read(&file).unwrap();
        let bridge = bridge_at_origin(&rig, ORIGIN).await;
        let (head, body) = bridge.http("GET", "/preview?posts=m1", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(body, r#"{"posts":{}}"#);
        bridge.stop().await;
        let log = fs::read_to_string(rig.path("startup.log")).unwrap();
        assert!(!log.contains("Chat previews: dropped"), "{log}");
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
        assert_eq!(fs::read(file).unwrap(), bytes);
    })
    .await;
}

#[tokio::test]
async fn three_maximum_length_links_fit_one_preview_request() {
    guard(async {
        // Synthetic: all three hosts fail the pure guard, so no DNS or fetch is needed.
        let rig = Rig::new();
        let bridge = bridge_at_origin(&rig, ORIGIN).await;
        let prefixes = [
            "https://machine.ts.net/",
            "https://127.0.0.1/",
            "https://chat.example.invalid/",
        ];
        for lengths in [[2048; 3], [2013, prefixes[1].len(), prefixes[2].len()]] {
            let urls: Vec<_> = prefixes
                .iter()
                .zip(lengths)
                .map(|(p, n)| format!("{p}{}", "x".repeat(n - p.len())))
                .collect();
            let body = serde_json::to_vec(&serde_json::json!({"post":"m1","urls":urls})).unwrap();
            assert_eq!(body.len(), if lengths[0] == 2048 { 6175 } else { 2091 });
            let (head, reply) = bridge
                .file_http(
                    "POST",
                    "/preview",
                    &[
                        ("tailscale-user-login", OWNER),
                        ("origin", ORIGIN),
                        ("content-type", "application/json"),
                    ],
                    &body,
                    false,
                )
                .await;
            assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
            assert_eq!(reply, br#"{"cards":[]}"#);
        }
        bridge.stop().await;
    })
    .await;
}

#[tokio::test]
async fn trailing_dot_origin_skips_its_own_link_before_fetch() {
    guard(async {
        // Synthetic: the canonical host and its absolute DNS spelling name the same fixture.
        let origin = "https://chat.fixture.invalid.";
        let rig = Rig::new();
        let bridge = bridge_at_origin(&rig, origin).await;
        let (head, body) = bridge
            .file_http(
                "POST",
                "/preview",
                &[
                    ("tailscale-user-login", OWNER),
                    ("origin", origin),
                    ("content-type", "application/json"),
                ],
                br#"{"post":"m1","urls":["https://chat.fixture.invalid/"]}"#,
                false,
            )
            .await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(body, br#"{"cards":[]}"#);
        bridge.stop().await;
        // Every started getter logs its outcome before the POST completes.
        assert!(!fs::read_to_string(rig.path("startup.log"))
            .unwrap()
            .contains("Chat preview "));
    })
    .await;
}

#[tokio::test]
async fn address_origin_disables_only_previews() {
    guard(async {
        let rig = Rig::new();
        let bridge = bridge_at_origin(&rig, "https://127.0.0.1").await;
        let (head, body) = bridge.http("GET", "/preview?posts=m1", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 404 "), "{head}");
        assert_eq!(body, r#"{"error":"disabled"}"#);
        assert!(!rig.path("previews").exists());
        bridge.stop().await;
        let log = fs::read_to_string(rig.path("startup.log")).unwrap();
        assert_eq!(
            log.lines()
                .filter(|line| line.contains("previews off:"))
                .count(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn preview_store_overlapping_a_served_root_fails_closed() {
    guard(async {
        let rig = Rig::new();
        let pages = rig.path("pages");
        let dir = pages.join("previews");
        fs::create_dir(&pages).unwrap();
        fs::write(pages.join("index.html"), "sealed fixture").unwrap();
        let bridge = rig
            .bridge_with(
                &rig.path("never-used.sock"),
                &[
                    Path::new("--page-dir"),
                    &pages,
                    Path::new("--previews-dir"),
                    &dir,
                ],
            )
            .await;
        let (head, body) = bridge.http("GET", "/preview?posts=m1", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 503 "), "{head}");
        assert_eq!(body, r#"{"error":"store"}"#);
        assert!(!dir.exists());
        bridge.stop().await;
    })
    .await;
}

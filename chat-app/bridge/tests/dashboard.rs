#![allow(clippy::unwrap_used, clippy::expect_used)]

#[allow(dead_code)]
mod support;

use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{symlink, DirBuilderExt},
    path::{Path, PathBuf},
    time::Duration,
};
use support::{guard, Bridge, Rig, ORIGIN, OWNER};

const CATALOG: &str = "/dashboard/catalog?channel=demo%2Fproject";
const PAGE: &str = "/dashboard/pages/worker--chart?channel=demo%2Fproject";
const FRAME: &[(&str, &str)] = &[
    ("Tailscale-User-Login", OWNER),
    ("Sec-Fetch-Dest", "iframe"),
    ("Sec-Fetch-Site", "same-origin"),
];

struct Fixture {
    rig: Rig,
    root: PathBuf,
    slot: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let rig = Rig::new();
        let root = rig.path("dashboard");
        let slot = root.join("project/worker");
        fs::create_dir_all(&slot).unwrap();
        fs::write(root.join("catalog.json"), br#"{"channels":[{"id":"demo/project","folder":"project","publishers":[{"slot":"worker","by":"demo/worker"}]},{"id":"elsewhere","folder":"empty","publishers":[]}]}"#).unwrap();
        Self { rig, root, slot }
    }

    fn stage(&self, title: &str, html: &str) {
        fs::write(
            self.slot.join(".next"),
            format!("{}\n{html}", json!({"title": title, "updated_at": 10})),
        )
        .unwrap();
    }

    fn commit(&self) {
        fs::rename(
            self.slot.join(".next"),
            self.slot.join("worker--chart.page"),
        )
        .unwrap();
    }

    async fn start(&self, extra: &[&Path]) -> Bridge {
        let mut args = vec![Path::new("--dashboard-dir"), self.root.as_path()];
        args.extend_from_slice(extra);
        self.rig
            .bridge_with(&self.rig.path("absent.sock"), &args)
            .await
    }
}

fn assert_shell_policy(head: &str) {
    let policy = format!("frame-ancestors 'none'; frame-src {ORIGIN}/dashboard/pages/");
    let policies: Vec<_> = head
        .lines()
        .filter_map(|line| line.strip_prefix("content-security-policy: "))
        .collect();
    assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
    assert_eq!(policies, [policy.as_str()], "{head}");
}

async fn until(bridge: &Bridge, code: u16, first_title: Option<&str>) -> Value {
    let mut ticks = tokio::time::interval(Duration::from_millis(200));
    loop {
        ticks.tick().await;
        let (head, body) = bridge.http("GET", CATALOG, &[OWNER]).await;
        if !head.starts_with(&format!("HTTP/1.1 {code}")) {
            continue;
        }
        if code != 200 {
            return Value::Null;
        }
        let list: Value = serde_json::from_str(&body).unwrap();
        if list["pages"][0]["title"].as_str() == first_title {
            return list;
        }
    }
}

#[tokio::test]
async fn direct_drop_replaces_and_removes() {
    guard(async {
        let f = Fixture::new();
        f.stage("First", "<p>First</p>");
        let bridge = f.start(&[]).await;
        assert_eq!(until(&bridge, 200, None).await, json!({"pages":[]}));
        f.commit();
        assert_eq!(until(&bridge, 200, Some("First")).await, json!({"pages":[{"title":"First","id":"worker--chart","updated_at":10,"by":"demo/worker"}]}));
        f.stage("Second", "<p>Second</p>");
        f.commit();
        until(&bridge, 200, Some("Second")).await;
        assert_eq!(bridge.file_http("GET", PAGE, FRAME, b"", false).await.1, b"<p>Second</p>");
        fs::remove_file(f.slot.join("worker--chart.page")).unwrap();
        assert_eq!(until(&bridge, 200, None).await, json!({"pages":[]}));
        assert!(bridge.file_http("GET", PAGE, FRAME, b"", false).await.0.starts_with("HTTP/1.1 404"));
        bridge.stop().await;
    }).await;
}

#[tokio::test]
async fn page_requires_owner_and_frame_scope() {
    guard(async {
        let f = Fixture::new();
        f.stage("Example", "<p>Plain chart</p>");
        f.commit();
        let bridge = f.start(&[]).await;
        until(&bridge, 200, Some("Example")).await;
        assert!(bridge
            .http("GET", CATALOG, &["other@example.invalid"])
            .await
            .0
            .starts_with("HTTP/1.1 403"));
        let (head, body) = bridge.file_http("GET", PAGE, FRAME, b"", false).await;
        assert_eq!(body, b"<p>Plain chart</p>");
        for field in [
            "content-type: text/html; charset=utf-8",
            "cache-control: no-store",
            "x-content-type-options: nosniff",
            "referrer-policy: no-referrer",
            "x-dns-prefetch-control: off",
            "content-security-policy: sandbox;",
            "script-src 'none'",
            "object-src 'none'",
            "frame-ancestors 'self'",
            "form-action 'none'",
            "permissions-policy:",
        ] {
            assert!(head.contains(field), "missing {field}: {head}");
        }
        assert!(!head.contains("allow-scripts"));
        for (path, headers, code) in [
            (PAGE, &FRAME[..1], 403),
            (
                PAGE,
                &[(FRAME[0]), (FRAME[1]), ("Sec-Fetch-Site", "cross-site")][..],
                403,
            ),
            (
                PAGE,
                &[
                    ("Tailscale-User-Login", "other@example.invalid"),
                    (FRAME[1]),
                    (FRAME[2]),
                ][..],
                403,
            ),
            (
                PAGE,
                &[(FRAME[0]), (FRAME[1]), (FRAME[1]), (FRAME[2])][..],
                403,
            ),
            (
                "/dashboard/pages/worker--chart?channel=elsewhere",
                FRAME,
                404,
            ),
        ] {
            let (head, body) = bridge.file_http("GET", path, headers, b"", false).await;
            assert!(head.starts_with(&format!("HTTP/1.1 {code}")), "{head}");
            assert!(!body.starts_with(b"<p>"));
        }
        for path in ["/", "/index.html"] {
            let (head, _) = bridge.http("GET", path, &[OWNER]).await;
            assert_shell_policy(&head);
        }
        bridge.stop().await;
    })
    .await;
}

#[tokio::test]
async fn catalogue_refuses_cross_site_and_is_resource_isolated() {
    guard(async {
        let f = Fixture::new();
        let bridge = f.start(&[]).await;
        until(&bridge, 200, None).await;
        for (site, expected) in [
            ("cross-site", 403),
            ("same-site", 403),
            ("same-origin", 200),
        ] {
            let (head, _) = bridge
                .file_http(
                    "GET",
                    CATALOG,
                    &[FRAME[0], ("Sec-Fetch-Site", site)],
                    b"",
                    false,
                )
                .await;
            assert!(head.starts_with(&format!("HTTP/1.1 {expected}")), "{head}");
            assert!(head.contains("cross-origin-resource-policy: same-origin"));
        }
        bridge.stop().await;
    })
    .await;
}

#[tokio::test]
async fn overlapping_roots_stop_before_initialization() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    guard(async {
        for conflict in [
            "assets",
            "parent",
            "files",
            "notify",
            "share",
            "alias",
            "sections-equal",
            "sections-child",
            "sections-parent",
        ] {
            let f = Fixture::new();
            let alias = f.rig.path("alias");
            symlink(&f.slot, &alias).unwrap();
            let files = if conflict == "files" {
                f.slot.join("not/yet/created")
            } else {
                f.rig.path("files")
            };
            let notify = if conflict == "notify" {
                f.slot.join("private")
            } else {
                f.rig.path("private")
            };
            let assets = match conflict {
                "assets" => f.slot.clone(),
                "parent" => f.rig.path(""),
                "alias" => alias.clone(),
                _ => f.rig.path("web"),
            };
            fs::create_dir_all(&assets).unwrap();
            fs::write(assets.join("index.html"), "Index").unwrap();
            let share = if conflict == "share" {
                f.root.clone()
            } else {
                f.rig.path("share")
            };
            fs::create_dir_all(&share).unwrap();
            let sections = match conflict {
                "sections-equal" => f.root.clone(),
                "sections-child" => f.slot.join("not/yet/created"),
                "sections-parent" => f.rig.path(""),
                _ => f.rig.path("sections"),
            };
            let mut cmd = f.rig.child(env!("CARGO_BIN_EXE_atm-chat-bridge"));
            let mut child = cmd
                .args([
                    "--port",
                    "0",
                    "--owner-login",
                    OWNER,
                    "--public-origin",
                    ORIGIN,
                    "--socket",
                ])
                .arg(f.rig.path("absent.sock"))
                .arg("--dashboard-dir")
                .arg(&f.root)
                .arg("--files-dir")
                .arg(&files)
                .arg("--notify-dir")
                .arg(&notify)
                .arg("--page-dir")
                .arg(&assets)
                .arg("--serve-root")
                .arg(share)
                .arg("--sections-dir")
                .arg(&sections)
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let ready = BufReader::new(child.stdout.take().unwrap())
                .lines()
                .next_line()
                .await
                .unwrap();
            assert_eq!(ready, None, "{conflict}: listener started");
            assert!(!child.wait().await.unwrap().success());
            let mut error = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .await
                .unwrap();
            assert!(
                error.contains("overlapping Dashboard root"),
                "{conflict}: {error}"
            );
            assert!(
                !files.exists() && !notify.exists(),
                "{conflict}: store created"
            );
            if conflict == "sections-child" {
                assert!(!sections.exists(), "sections directory created");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn dashboard_and_sections_accept_disjoint_sibling_stores() {
    guard(async {
        let f = Fixture::new();
        let sections = f.rig.path("sections");
        fs::DirBuilder::new().mode(0o700).create(&sections).unwrap();
        f.stage("Example", "<p>Plain chart</p>");
        f.commit();
        let bridge = f.start(&[Path::new("--sections-dir"), &sections]).await;
        until(&bridge, 200, Some("Example")).await;
        let (head, body) = bridge.http("GET", "/settings/sections", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"revision":0,"sections":[]})
        );
        bridge.stop().await;
    })
    .await;
}

#[tokio::test]
async fn dashboard_rejects_invalid_store_and_recovers() {
    guard(async {
        let f = Fixture::new();
        let outside = f.rig.path("decoy.page");
        fs::write(&outside, "{\"title\":\"Decoy\",\"updated_at\":10}\nDecoy").unwrap();
        f.stage("At limit", &"x".repeat(256 * 1024));
        f.commit();
        let bridge = f.start(&[]).await;
        until(&bridge, 200, Some("At limit")).await;
        let final_path = f.slot.join("worker--chart.page");
        symlink(&outside, f.slot.join(".next")).unwrap();
        f.commit();
        until(&bridge, 503, None).await;
        assert!(bridge
            .file_http("GET", PAGE, FRAME, b"", false)
            .await
            .0
            .starts_with("HTTP/1.1 503"));
        f.stage("Recovery", "<h1>Recovered</h1>");
        f.commit();
        until(&bridge, 200, Some("Recovery")).await;
        f.stage("Over limit", &"x".repeat(256 * 1024 + 1));
        f.commit();
        until(&bridge, 503, None).await;
        fs::remove_file(&final_path).unwrap();
        fs::hard_link(outside, final_path).unwrap();
        // Removing the bad candidate is enough to recover without a bridge restart.
        fs::remove_file(f.slot.join("worker--chart.page")).unwrap();
        until(&bridge, 200, None).await;
        bridge.stop().await;
    })
    .await;
}

#[tokio::test]
async fn no_dashboard_preserves_downloads_and_shell_policy() {
    guard(async {
        let rig = Rig::new();
        let files = rig.path("files");
        let share = rig.path("share");
        fs::create_dir(&share).unwrap();
        let html = share.join("sample.html");
        fs::write(&html, "<p>Attachment</p>").unwrap();
        let bridge = rig
            .bridge_with(
                &rig.path("absent.sock"),
                &[
                    Path::new("--files-dir"),
                    &files,
                    Path::new("--serve-root"),
                    &share,
                ],
            )
            .await;
        let (head, _) = bridge.http("GET", "/index.html", &[OWNER]).await;
        assert_shell_policy(&head);
        let path = format!("/file?p={}", html.display());
        let (head, body) = bridge.http("GET", &path, &[OWNER]).await;
        assert!(head.contains("content-type: application/octet-stream"));
        assert!(head.contains("content-disposition: attachment;"));
        assert!(head.contains("content-security-policy: sandbox; default-src 'none'"));
        assert_eq!(body, "<p>Attachment</p>");
        assert!(bridge
            .http("GET", &path, &["other@example.invalid"])
            .await
            .0
            .starts_with("HTTP/1.1 403"));
        bridge.stop().await;
    })
    .await;
}

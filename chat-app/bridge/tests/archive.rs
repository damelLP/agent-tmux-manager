#![allow(clippy::unwrap_used, clippy::expect_used)]
#[allow(dead_code)]
mod support;
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
};
use support::{guard, Bridge, Rig, ORIGIN, OWNER};

const PATH: &str = "/settings/archive";
const SECTIONS: &str = "/settings/sections";
const LOGIN: (&str, &str) = ("Tailscale-User-Login", OWNER);
const PUT: &[(&str, &str)] = &[
    LOGIN,
    ("Origin", ORIGIN),
    ("Content-Type", "application/json"),
];
async fn start(rig: &Rig, dir: &Path) -> Bridge {
    rig.bridge_with(
        &rig.path("unused.sock"),
        &[Path::new("--sections-dir"), dir],
    )
    .await
}
async fn call(
    b: &Bridge,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    status: u16,
) -> Value {
    let (head, data) = b.file_http(method, path, headers, body, false).await;
    assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
    for h in [
        "cache-control: no-store",
        "cross-origin-resource-policy: same-origin",
        "x-content-type-options: nosniff",
    ] {
        assert!(head.to_lowercase().contains(h), "{head}");
    }
    serde_json::from_slice(&data).unwrap()
}
async fn put(b: &Bridge, body: Value, status: u16) -> Value {
    call(
        b,
        "PUT",
        PATH,
        PUT,
        &serde_json::to_vec(&body).unwrap(),
        status,
    )
    .await
}
fn private(rig: &Rig) -> std::path::PathBuf {
    let dir = rig.path("settings");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    dir
}
#[tokio::test]
async fn archive_has_independent_cas_persistence_and_restart() {
    guard(async {
        let rig = Rig::new();
        let dir = private(&rig);
        let b = start(&rig, &dir).await;
        let sections = dir.join(".sections.json");
        let old = fs::read(&sections).unwrap();
        assert_eq!(
            call(&b, "GET", PATH, &[LOGIN], &[], 200).await,
            json!({"revision":0,"archived":[]})
        );
        let first = json!({"revision":0,"archived":["demo"]});
        let second = json!({"revision":0,"archived":["demo/lead+owner"]});
        let send = |v: Value| {
            let b = &b;
            async move {
                b.file_http("PUT", PATH, PUT, v.to_string().as_bytes(), false)
                    .await
            }
        };
        let (a, b2) = tokio::join!(send(first.clone()), send(second.clone()));
        let (win, lose, mut expected) = if a.0.starts_with("HTTP/1.1 200") {
            (a, b2, first)
        } else {
            (b2, a, second)
        };
        assert!(win.0.starts_with("HTTP/1.1 200"));
        assert!(lose.0.starts_with("HTTP/1.1 409"));
        expected["revision"] = json!(1);
        assert_eq!(serde_json::from_slice::<Value>(&win.1).unwrap(), expected);
        assert_eq!(win.1, lose.1);
        assert_eq!(fs::read(&sections).unwrap(), old);
        let archive = dir.join(".archive.json");
        let saved = fs::read(&archive).unwrap();
        assert_eq!(
            fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
            0o600
        );
        call(
            &b,
            "PUT",
            SECTIONS,
            PUT,
            br#"{"revision":0,"sections":[]}"#,
            200,
        )
        .await;
        assert_eq!(fs::read(&archive).unwrap(), saved);
        b.stop().await;
        // The old sections-only reader still sees its original schema.
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(sections).unwrap()).unwrap(),
            json!({"owner_login":OWNER,"layout":{"revision":1,"sections":[]}})
        );
        let b = start(&rig, &dir).await;
        assert_eq!(call(&b, "GET", PATH, &[LOGIN], &[], 200).await, expected);
        for bad in [
            b"{".to_vec(),
            vec![b' '; 32769],
            String::from_utf8(saved)
                .unwrap()
                .replace(OWNER, "other")
                .into_bytes(),
        ] {
            fs::write(&archive, &bad).unwrap();
            call(&b, "GET", PATH, &[LOGIN], &[], 503).await;
            put(&b, expected.clone(), 503).await;
            assert_eq!(fs::read(&archive).unwrap(), bad);
            call(&b, "GET", SECTIONS, &[LOGIN], &[], 200).await;
        }
    })
    .await;
}
#[tokio::test]
async fn private_archive_bounds_and_denials() {
    guard(async {
        let rig = Rig::new();
        let disabled = rig.bridge(&rig.path("unused.sock")).await;
        call(&disabled, "GET", PATH, &[LOGIN], &[], 404).await;
        let dir = private(&rig);
        let b = start(&rig, &dir).await;
        call(&b, "GET", PATH, &[], &[], 403).await;
        call(&b, "PUT", PATH, &[LOGIN], &[], 403).await;
        call(
            &b,
            "GET",
            PATH,
            &[LOGIN, ("Sec-Fetch-Site", "cross-site")],
            &[],
            403,
        )
        .await;
        call(&b, "PUT", PATH, PUT, &vec![b' '; 32769], 413).await;
        for archived in [
            json!([""]),
            json!(["id", "id"]),
            json!(["a".repeat(132)]),
            json!(["bad_"]),
            json!((0..201).map(|n| n.to_string()).collect::<Vec<_>>()),
        ] {
            put(&b, json!({"revision":0,"archived":archived}), 400).await;
        }
        put(
            &b,
            json!({"revision":9_007_199_254_740_992u64,"archived":[]}),
            400,
        )
        .await;
        let addr = format!("{}/{}", "p".repeat(32), "a".repeat(32));
        let mut ids: Vec<_> = (0..199).map(|n| n.to_string()).collect();
        ids.push(format!("{addr}+{addr}"));
        assert_eq!(
            put(&b, json!({"revision":0,"archived":ids}), 200).await,
            json!({"revision":1,"archived":ids})
        );
        // Deny temp-file creation; a failed replacement cannot advance the revision.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let failed = put(&b, json!({"revision":1,"archived":[]}), 503).await;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(failed, json!({"error":"store"}));
        assert_eq!(
            call(&b, "GET", PATH, &[LOGIN], &[], 200).await,
            json!({"revision":1,"archived":ids})
        );
    })
    .await;
}

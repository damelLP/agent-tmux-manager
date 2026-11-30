#![allow(clippy::unwrap_used, clippy::expect_used)]

#[allow(dead_code)]
mod support;

use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{symlink, DirBuilderExt, PermissionsExt},
    path::Path,
};

use serde_json::{json, Value};
use support::{guard, Bridge, Rig, ORIGIN, OWNER};

const PATH: &str = "/settings/sections";
const LOGIN: (&str, &str) = ("Tailscale-User-Login", OWNER);
const TYPE: (&str, &str) = ("Content-Type", "application/json");
const PUT: [(&str, &str); 3] = [LOGIN, ("Origin", ORIGIN), TYPE];
const EMPTY: &str = r#"{"revision":0,"sections":[]}"#;

fn private_dir(dir: &Path) {
    DirBuilder::new().mode(0o700).create(dir).unwrap();
}

async fn bridge(rig: &Rig, dir: &Path) -> Bridge {
    rig.bridge_with(
        &rig.path("unused.sock"),
        &[Path::new("--sections-dir"), dir],
    )
    .await
}

async fn response(
    bridge: &Bridge,
    method: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    chunked: bool,
    status: u16,
) -> Vec<u8> {
    let (head, data) = bridge.file_http(method, PATH, headers, body, chunked).await;
    assert!(head.starts_with(&format!("HTTP/1.1 {status} ")), "{head}");
    let head = head.to_ascii_lowercase();
    assert!(head.contains("\r\ncache-control: no-store"), "{head}");
    assert!(
        head.contains("\r\ncross-origin-resource-policy: same-origin"),
        "{head}"
    );
    assert!(
        head.contains("\r\nx-content-type-options: nosniff"),
        "{head}"
    );
    assert!(!head.contains("access-control-allow-"), "{head}");
    data
}

async fn get(bridge: &Bridge) -> Value {
    serde_json::from_slice(&response(bridge, "GET", &[LOGIN], &[], false, 200).await).unwrap()
}

async fn put(bridge: &Bridge, layout: &Value, status: u16) -> Value {
    let data = serde_json::to_vec(layout).unwrap();
    serde_json::from_slice(&response(bridge, "PUT", &PUT, &data, false, status).await).unwrap()
}

fn section(id: u64, name: &str, channels: Value) -> Value {
    json!({"id":format!("00000000-0000-4000-8000-{id:012x}"),"name":name,"channels":channels})
}

#[tokio::test]
async fn sections_disabled_is_private_json_not_static_fallback() {
    guard(async {
        let rig = Rig::new();
        let bridge = rig.bridge(&rig.path("unused.sock")).await;
        let (head, body) = bridge.http("GET", PATH, &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
        assert_eq!(body, r#"{"error":"disabled"}"#);
        assert_eq!(
            response(&bridge, "GET", &[], &[], false, 403).await,
            br#"{"error":"identity"}"#
        );
    })
    .await;
}

#[tokio::test]
async fn sections_private_http_contract() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("layout");
        private_dir(&dir);
        let bridge = bridge(&rig, &dir).await;
        assert_eq!(get(&bridge).await, json!({"revision":0,"sections":[]}));
        for logins in [
            &[][..],
            &[LOGIN, LOGIN],
            &[("Tailscale-User-Login", "other@example.invalid")],
        ] {
            for method in ["GET", "PUT"] {
                assert_eq!(
                    response(&bridge, method, logins, &[], false, 403).await,
                    br#"{"error":"identity"}"#
                );
            }
        }
        for method in ["GET", "PUT"] {
            for site in ["cross-site", "same-site"] {
                let mut headers = PUT.to_vec();
                headers.extend([("Sec-Fetch-Site", "same-origin"), ("Sec-Fetch-Site", site)]);
                assert_eq!(
                    response(&bridge, method, &headers, &[], false, 403).await,
                    br#"{"error":"site"}"#
                );
            }
        }
        for origins in [
            &[][..],
            &["null"],
            &["https://other.example.invalid"],
            &[ORIGIN, ORIGIN],
        ] {
            let mut headers = vec![LOGIN, TYPE];
            headers.extend(origins.iter().map(|origin| ("Origin", *origin)));
            assert_eq!(
                response(&bridge, "PUT", &headers, EMPTY.as_bytes(), false, 403).await,
                br#"{"error":"origin"}"#
            );
        }
        for media in [&[][..], &[("Content-Type", "text/plain")], &[TYPE, TYPE]] {
            let mut headers = vec![LOGIN, ("Origin", ORIGIN)];
            headers.extend_from_slice(media);
            assert_eq!(
                response(&bridge, "PUT", &headers, EMPTY.as_bytes(), false, 415).await,
                br#"{"error":"type"}"#
            );
        }
        assert!(response(
            &bridge,
            "HEAD",
            &[LOGIN, ("Sec-Fetch-Site", "none")],
            &[],
            false,
            200
        )
        .await
        .is_empty());
        response(&bridge, "POST", &PUT, EMPTY.as_bytes(), false, 405).await;
        assert_eq!(get(&bridge).await, json!({"revision":0,"sections":[]}));

        let mut headers = PUT.to_vec();
        headers.push(("Sec-Fetch-Site", "same-origin"));
        let data = response(&bridge, "PUT", &headers, EMPTY.as_bytes(), false, 200).await;
        assert_eq!(
            serde_json::from_slice::<Value>(&data).unwrap(),
            json!({"revision":1,"sections":[]})
        );
    })
    .await;
}

#[tokio::test]
async fn sections_bounds() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("layout");
        private_dir(&dir);
        let bridge = bridge(&rig, &dir).await;
        let mut body = EMPTY.as_bytes().to_vec();
        body.resize(32_768, b' ');
        response(&bridge, "PUT", &PUT, &body, true, 200).await;
        body.push(b' ');
        for chunked in [true, false] {
            assert_eq!(response(&bridge, "PUT", &PUT, &body, chunked, 413).await, br#"{"error":"size"}"#);
        }
        for invalid in [
            json!({"revision":-1,"sections":[]}),
            json!({"revision":1.0,"sections":[]}),
            json!({"revision":9_007_199_254_740_992_u64,"sections":[]}),
            json!({"revision":1,"sections":[],"path":"unused"}),
            json!({"revision":1,"sections":[{"id":"bad","name":"Name","channels":[]}]}),
            json!({"revision":1,"sections":[section(1,"Name",json!([])),section(1,"Other",json!([]))]}),
            json!({"revision":1,"sections":[section(1,"Name",json!([])),section(2,"Name",json!([]))]}),
            json!({"revision":1,"sections":[section(1,"Name",json!(["demo","demo"]))]}),
            json!({"revision":1,"sections":[section(1,"Name",json!(["demo"])),section(2,"Other",json!(["demo"]))]}),
            json!({"revision":1,"sections":[section(1," Name",json!([]))]}),
            json!({"revision":1,"sections":[section(1,"Na\nme",json!([]))]}),
            json!({"revision":1,"sections":[section(1,"Na\u{2028}me",json!([]))]}),
            json!({"revision":1,"sections":[section(1,&format!("{}z","é".repeat(32)),json!([]))]}),
            json!({"revision":1,"sections":[section(1,"Name",json!(["a".repeat(81)]))]}),
            json!({"revision":1,"sections":[section(1,"Name",json!(["not an id"]))]}),
        ] {
            assert_eq!(put(&bridge, &invalid, 400).await, json!({"error":"layout"}), "{invalid}");
        }
        assert_eq!(response(&bridge, "PUT", &PUT, br#"{"revision":1,"revision":1,"sections":[]}"#, false, 400).await, br#"{"error":"layout"}"#);

        let mut largest = (1..=16)
            .map(|i| section(i, &format!("Section {i}"), json!([])))
            .collect::<Vec<_>>();
        largest[0]["name"] = json!("é".repeat(32));
        largest[0]["channels"] = json!((0..128).map(|i| format!("a-{i}")).collect::<Vec<_>>());
        largest[1]["channels"] = json!((0..128).map(|i| format!("b-{i}")).collect::<Vec<_>>());
        let mut over_sections = largest.clone();
        over_sections.push(section(17, "Extra", json!([])));
        let mut over_one = largest.clone();
        over_one[0]["channels"].as_array_mut().unwrap().push(json!("new"));
        over_one[1]["channels"].as_array_mut().unwrap().pop();
        let mut over_total = largest.clone();
        over_total[2]["channels"] = json!(["extra"]);
        for sections in [over_sections, over_one, over_total] {
            put(&bridge, &json!({"revision":1,"sections":sections}), 400).await;
        }
        assert_eq!(get(&bridge).await, json!({"revision":1,"sections":[]}));
        assert_eq!(put(&bridge, &json!({"revision":1,"sections":largest}), 200).await, json!({"revision":2,"sections":largest}));
    })
    .await;
}

#[tokio::test]
async fn sections_cas_competing_writes() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("layout");
        private_dir(&dir);
        let first = bridge(&rig, &dir).await;
        let request_a = json!({"revision":0,"sections":[section(1,"Learning",json!(["demo","demo/tutor+owner"]))]}).to_string();
        let request_b = json!({"revision":0,"sections":[section(2,"Builds",json!(["owner+system"]))]}).to_string();
        let start = tokio::sync::Barrier::new(2);
        let submit = |data: String| {
            let (first, start) = (&first, &start);
            async move {start.wait().await; first.file_http("PUT", PATH, &PUT, data.as_bytes(), false).await}
        };
        let (a, b) = tokio::join!(submit(request_a.clone()), submit(request_b.clone()));
        let (won, lost, submitted) = if a.0.starts_with("HTTP/1.1 200") { (a, b, request_a) } else { (b, a, request_b) };
        assert!(won.0.starts_with("HTTP/1.1 200"), "{}", won.0);
        assert!(lost.0.starts_with("HTTP/1.1 409"), "{}", lost.0);
        let mut expected: Value = serde_json::from_str(&submitted).unwrap();
        expected["revision"] = json!(1);
        for data in [&won.1, &lost.1] {
            assert_eq!(serde_json::from_slice::<Value>(data).unwrap(), expected);
        }
        let file = dir.join(".sections.json");
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(file).unwrap()).unwrap(), json!({"owner_login":OWNER,"layout":expected}));
        first.stop().await;
        let restarted = bridge(&rig, &dir).await;
        assert_eq!(get(&restarted).await, expected);
    })
    .await;
}

#[tokio::test]
async fn sections_invalid_store_never_falls_back_to_writable_empty_state() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("layout");
        private_dir(&dir);
        let first = bridge(&rig, &dir).await;
        let state = dir.join(".sections.json");
        let original = fs::read(&state).unwrap();
        let second = bridge(&rig, &dir).await;
        response(&second, "GET", &[LOGIN], &[], false, 503).await;
        second.stop().await;
        assert_eq!(get(&first).await, json!({"revision":0,"sections":[]}));

        for data in [b"{".to_vec(), vec![b' ';32_769], br#"{"owner_login":"unrelated","layout":{"revision":0,"sections":[]}}"#.to_vec()] {
            fs::write(&state, &data).unwrap();
            assert_eq!(put(&first, &json!({"revision":0,"sections":[]}), 503).await, json!({"error":"store"}));
            assert_eq!(fs::read(&state).unwrap(), data);
        }
        fs::write(&state, br#"{"owner_login":"owner@example.invalid","layout":{"revision":9007199254740991,"sections":[]}}"#).unwrap();
        put(&first, &json!({"revision":9_007_199_254_740_991_u64,"sections":[]}), 503).await;
        assert_eq!(get(&first).await["revision"], json!(9_007_199_254_740_991_u64));
        fs::remove_file(&state).unwrap();
        response(&first, "GET", &[LOGIN], &[], false, 503).await;
        assert!(!state.exists());
        let target = rig.path("private-copy");
        fs::write(&target, &original).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&target, &state).unwrap();
        response(&first, "GET", &[LOGIN], &[], false, 503).await;
        assert_eq!(fs::read(target).unwrap(), original);
        let (head, _) = first.http("GET", "/", &[OWNER]).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    })
    .await;
}

#[tokio::test]
async fn sections_startup_excludes_the_missing_default_page_destination() {
    guard(async {
        let rig = Rig::new();
        let root = rig.path("site");
        private_dir(&root);
        let binary = root.join("bridge");
        // Keep the executable's writer in a separate process so sibling forks cannot inherit it.
        let copy = rig
            .child("cp")
            .args(["--", env!("CARGO_BIN_EXE_atm-chat-bridge")])
            .arg(&binary)
            .status()
            .await
            .unwrap();
        assert!(copy.success(), "copy bridge fixture: {copy}");
        assert!(!root.join("web/dist").exists());
        let disjoint = root.join("layout");
        private_dir(&disjoint);
        for (dir, status) in [(&root, 503), (&disjoint, 200)] {
            let bridge = rig
                .bridge_from(
                    &binary,
                    &rig.path("unused.sock"),
                    &[Path::new("--sections-dir"), dir],
                )
                .await;
            response(&bridge, "GET", &[LOGIN], &[], false, status).await;
            assert_eq!(dir.join(".sections.json").is_file(), status == 200);
            let (head, _) = bridge.http("GET", "/", &[OWNER]).await;
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            bridge.stop().await;
        }
    })
    .await;
}

#[tokio::test]
async fn sections_store_fails_closed_for_nonprivate_and_served_directories() {
    guard(async {
        let rig = Rig::new();
        let dir = rig.path("layout");
        private_dir(&dir);
        let dir_alias = rig.path("alias");
        symlink(&dir, &dir_alias).unwrap();
        let alias = bridge(&rig, &dir_alias).await;
        response(&alias, "GET", &[LOGIN], &[], false, 503).await;
        assert!(!dir.join(".sections.json").exists());
        let web = rig.path("web");
        fs::create_dir(&web).unwrap();
        fs::write(web.join("index.html"), "fixture").unwrap();
        let inside = web.join("layout");
        private_dir(&inside);
        let nested = rig
            .bridge_with(
                &rig.path("unused.sock"),
                &[
                    Path::new("--page-dir"),
                    &web,
                    Path::new("--sections-dir"),
                    &inside,
                ],
            )
            .await;
        response(&nested, "GET", &[LOGIN], &[], false, 503).await;
        assert!(!inside.join(".sections.json").exists());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let public = bridge(&rig, &dir).await;
        response(&public, "GET", &[LOGIN], &[], false, 503).await;
        assert!(!dir.join(".sections.json").exists());
    })
    .await;
}

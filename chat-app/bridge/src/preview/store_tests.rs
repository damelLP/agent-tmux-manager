#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::timeout,
};

const OWN: &str = "chat.fixture.invalid";
const URL: &str = "https://page.fixture.invalid/one";
const NEXT: &str = "https://page.fixture.invalid/two";

fn id(n: usize) -> PostId {
    PostId(format!("m{n}"))
}

fn card(url: String, title: &str) -> Card {
    Card::new(
        url,
        Page {
            title: title.into(),
            site: "Fixture".into(),
            description: None,
            image: None,
        },
        42,
    )
}

fn add(data: &mut Data, post: PostId, card: Card) {
    let url = card.url.clone();
    assert!(data.set(post, std::slice::from_ref(&url), Some(card)));
}

#[test]
fn set_keeps_retained_and_removed_records_in_requested_order() {
    let mut data = Data::empty("fixture".into());
    let post = id(1);
    let urls = [URL.into(), NEXT.into()];
    let a = card(URL.into(), "old A");
    let b = card(NEXT.into(), "old B");
    assert!(data.set(post.clone(), &urls, Some(a.clone())));
    assert!(data.set(post.clone(), &urls, Some(b.clone())));
    assert_eq!(data.cards(&post), [a.clone(), b.clone()]);
    let reversed = [NEXT.into(), URL.into()];
    assert!(data.set(post.clone(), &reversed, None));
    assert_eq!(data.cards(&post), [b.clone(), a]);
    assert!(data.remove(&post, URL));
    assert!(data.contains(&post, URL));
    assert!(!data.set(post.clone(), &reversed, Some(card(URL.into(), "late A"))));
    assert_eq!(data.cards(&post), [b]);
    assert!(data.set(post.clone(), &[], None));
    assert!(!data.contains(&post, URL));
    assert!(data.cards(&post).is_empty());
}

#[test]
fn posts_without_cards_do_not_evict_cards() {
    let mut data = Data::empty("fixture".into());
    for n in 1..=10 {
        add(&mut data, id(n), card(URL.into(), "kept"));
    }
    for n in 11..=510 {
        data.set(id(n), &[URL.into()], None);
    }
    data.encode().unwrap();
    assert_eq!(
        (1..=10).filter(|n| data.cards(&id(*n)).len() == 1).count(),
        10
    );
    assert_eq!(data.posts.len(), 10);
}

#[test]
fn old_post_is_evicted_on_the_501st_even_if_edited() {
    let mut data = Data::empty("fixture".into());
    for n in 1..=500 {
        add(&mut data, id(n), card(URL.into(), "card"));
    }
    assert!(data.encode().unwrap().len() < CAP);
    assert_eq!(data.posts.len(), 500);
    assert!(data.remove(&id(1), URL));
    assert!(data.contains(&id(1), URL));
    assert!(data.set(
        id(1),
        &[NEXT.into(), URL.into()],
        Some(card(NEXT.into(), "edit"))
    ));
    add(&mut data, id(501), card(URL.into(), "newest"));
    data.encode().unwrap();
    assert_eq!(data.posts.len(), 500);
    assert!(!data.contains(&id(1), URL));
    assert_eq!(data.cards(&id(2)).len(), 1);
    assert_eq!(data.cards(&id(501))[0].title, "newest");
}

#[test]
fn size_cap_counts_json_bytes_and_evicts_whole_oldest_posts() {
    let mut data = Data::empty("fixture".into());
    for n in 1..=120 {
        let url = format!("{URL}/{}?tag={n}", "x".repeat(1800));
        let mut card = card(url, &"海".repeat(140));
        card.description = Some("🦀".repeat(280));
        add(&mut data, id(n), card);
    }
    assert_eq!(data.posts.len(), 120);
    let bytes = data.encode().unwrap();
    assert!(
        bytes.len() <= 256 * 1024 && bytes.len() > 250 * 1024,
        "{} bytes",
        bytes.len()
    );
    assert!(data.cards(&id(1)).is_empty());
    assert_eq!(data.cards(&id(120)).len(), 1);
    let ids: Vec<_> = data
        .posts
        .iter()
        .map(|p| p.id.0.trim_start_matches('m').parse::<usize>().unwrap())
        .collect();
    assert_eq!(ids, (ids[0]..=120).collect::<Vec<_>>());
    assert!(
        serde_json::from_slice::<Data>(&bytes)
            .unwrap()
            .cards(&id(120))
            .len()
            == 1
    );
}

#[test]
fn private_store_refuses_owner_overlap_symlink_and_mode_mismatch() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("previews");
    let open = |owner: &str| Store::open(dir.clone(), vec![], owner.into(), OWN);
    let store = open("fixture").unwrap();
    assert!(
        open("fixture").is_err(),
        "two writers would clobber the same store"
    );
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(dir.join(FILE)).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(store);
    assert!(open("someone-else").is_err());
    assert!(Store::open(dir.clone(), vec![root.path().into()], "fixture".into(), OWN).is_err());
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&dir, &alias).unwrap();
    assert!(Store::open(alias, vec![], "fixture".into(), OWN).is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(open("fixture").is_err());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(dir.join(FILE), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(open("fixture").is_err());
}

#[test]
fn malformed_stored_schema_is_refused_without_rewriting() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("previews");
    let open = || Store::open(dir.clone(), vec![], "fixture".into(), OWN);
    let store = open().unwrap();
    store
        .transact(|data| data.set(id(1), &[URL.into()], Some(card(URL.into(), "fixture"))))
        .unwrap();
    drop(store);
    let good: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(FILE)).unwrap()).unwrap();
    for (path, value) in [
        (
            "/posts/0/records",
            serde_json::json!([{"listed":URL},{"listed":NEXT},{"removed":"a"},{"removed":"b"}]),
        ),
        ("/owner", serde_json::json!("other")),
        (
            "/posts",
            serde_json::json!([good["posts"][0], good["posts"][0]]),
        ),
        ("extra", serde_json::json!("unexpected")),
    ] {
        let mut bad = good.clone();
        if path.starts_with('/') {
            *bad.pointer_mut(path).unwrap() = value;
        } else {
            bad[path] = value;
        }
        fs::write(dir.join(FILE), serde_json::to_vec(&bad).unwrap()).unwrap();
        let err = open().err().unwrap_or_else(|| panic!("accepted {path}"));
        assert!(
            err.to_string().contains(FILE),
            "wrong startup diagnosis for {path}: {err}"
        );
        assert_eq!(
            fs::read(dir.join(FILE)).unwrap(),
            serde_json::to_vec(&bad).unwrap()
        );
    }
    fs::write(dir.join(FILE), "{").unwrap();
    assert!(open().is_err());
    assert_eq!(fs::read(dir.join(FILE)).unwrap(), b"{");
}

#[test]
fn reopening_cleans_changed_links_card_text_and_unfinished_listings() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("previews");
    let open = |host| Store::open(dir.clone(), vec![], "fixture".into(), host);
    let store = open(OWN).unwrap();
    let moved = "https://moved.fixture.invalid/";
    let kept = card(URL.into(), "kept");
    store
        .transact(|data| {
            data.set(id(1), &[URL.into(), moved.into()], Some(kept.clone()));
            data.set(
                id(1),
                &[URL.into(), moved.into()],
                Some(card(moved.into(), "old")),
            )
        })
        .unwrap();
    drop(store);
    let file = dir.join(FILE);
    let mut fixture: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let rows = fixture["posts"].as_array_mut().unwrap();
    rows.push(serde_json::json!({"id":"m2","records":[{"listed":URL}]}));
    let original = fixture.clone();
    for (field, value) in [("url", moved), ("url", "not a link"), ("title", "")] {
        let mut fixture = original.clone();
        let obsolete = &mut fixture["posts"][0]["records"][1]["ready"];
        obsolete["url"] = NEXT.into();
        obsolete[field] = value.into();
        fs::write(&file, serde_json::to_vec(&fixture).unwrap()).unwrap();
        let reopened = open("moved.fixture.invalid").unwrap();
        assert_eq!(
            reopened.snapshot().cards(&id(1)),
            std::slice::from_ref(&kept)
        );
        let disk: Data = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(disk.posts.len(), 1);
        assert_eq!(disk.records(&id(1)), [Record::Ready(kept.clone())]);
    }
}

#[test]
fn a_saved_removal_is_not_refetched_after_reopen() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("previews");
    let reopen = || Store::open(dir.clone(), vec![], "fixture".into(), OWN).unwrap();
    let store = reopen();
    store
        .transact(|data| data.set(id(2), &[URL.into()], Some(card(URL.into(), "preview"))))
        .unwrap();
    store.transact(|data| data.remove(&id(2), URL)).unwrap();
    drop(store);
    let store = reopen();
    assert!(store.snapshot().contains(&id(2), URL));
    assert!(store.snapshot().cards(&id(2)).is_empty());
    assert!(fs::read_to_string(dir.join(FILE))
        .unwrap()
        .contains(r#""removed":"https://page.fixture.invalid/one""#));
    store
        .transact(|data| {
            data.set(
                id(2),
                &[URL.into()],
                Some(card(URL.into(), "must not revive")),
            )
        })
        .unwrap();
    assert!(store.snapshot().cards(&id(2)).is_empty());
}

#[tokio::test]
async fn an_expired_update_does_not_start_a_transaction() {
    let tmp = tempfile::tempdir().unwrap();
    let store =
        Arc::new(Store::open(tmp.path().join("previews"), vec![], "fixture".into(), OWN).unwrap());
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let attempted = started.clone();
    let outcome = store
        .update(
            Instant::now() - std::time::Duration::from_secs(1),
            move |data| {
                attempted.store(true, std::sync::atomic::Ordering::Release);
                data.set(id(1), &[URL.into()], Some(card(URL.into(), "expired")))
            },
        )
        .await;
    // Try the semaphore directly: the expired call must not have handed it to a detached writer.
    assert!(store.writer.clone().try_acquire_owned().is_ok());
    assert!(!started.load(std::sync::atomic::Ordering::Acquire));
    assert!(outcome.is_err());
    assert!(store.snapshot().cards(&id(1)).is_empty());
}

#[tokio::test]
async fn a_crash_after_staging_before_rename_keeps_the_committed_file() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("previews");
    let reopen = || Store::open(dir.clone(), vec![], "fixture".into(), OWN).unwrap();
    let store = reopen();
    store
        .transact(|data| data.set(id(1), &[URL.into()], Some(card(URL.into(), "committed"))))
        .unwrap();
    let prior = fs::read(dir.join(FILE)).unwrap();
    let mut replacement = (*store.snapshot()).clone();
    add(&mut replacement, id(2), card(NEXT.into(), "uncommitted"));
    let replacement = String::from_utf8(replacement.encode().unwrap()).unwrap();
    drop(store);
    // Synthetic writer holds after fsync, before rename. SIGKILL leaves its staged orphan behind.
    let script = r#"umask 077; printf '%s' "$2" > "$1/.staged" && sync -f "$1/.staged" || exit 1
        printf 'staged\n'; IFS= read -r gate; mv "$1/.staged" "$1/.previews.json""#;
    let mut child = Command::new("/bin/sh")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args(["-c", script, "stage-fixture"])
        .arg(&dir)
        .arg(replacement)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _gate = child.stdin.take().unwrap();
    let mut signal = BufReader::new(child.stdout.take().unwrap());
    timeout(crate::relay::IO * 3, async {
        let mut line = String::new();
        signal.read_line(&mut line).await.unwrap();
        assert_eq!(line, "staged\n");
        child.start_kill().unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(libc::SIGKILL));
    })
    .await
    .unwrap();
    assert!(dir.join(".staged").is_file());
    assert_eq!(fs::read(dir.join(FILE)).unwrap(), prior);
    let store = reopen();
    assert_eq!(store.snapshot().cards(&id(1))[0].title, "committed");
    assert!(store.snapshot().cards(&id(2)).is_empty());
}

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::{
    fd::AsRawFd,
    unix::fs::{MetadataExt, OpenOptionsExt},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{routing::get, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval, timeout, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::{files::detached, http::single_match, relay::IO};

const CATALOG: usize = 64 * 1024;
const MANIFEST: usize = 4 * 1024;
const PAGE: usize = 256 * 1024;
const TOTAL: usize = 8 * 1024 * 1024;
const POLICY: &str = "sandbox; default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; object-src 'none'; connect-src 'none'; worker-src 'none'; frame-src 'none'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'";
pub(crate) const PREFIX: &str = "/dashboard/pages/";
pub(crate) const CATALOG_ROUTE: &str = "/dashboard/catalog";

type Stamp = (u64, u64, i64, i64, i64, i64);
type Key = (usize, String);
type Index = BTreeMap<Key, (Stamp, File)>;
type Stamps = Vec<(Key, Stamp)>;
type Snapshot = HashMap<String, Vec<Entry>>;
type Scan = Result<Option<(Stamps, Snapshot)>>;
type ScanJob = io::Result<tokio::sync::oneshot::Receiver<Scan>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    channels: Vec<Channel>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Channel {
    id: String,
    folder: String,
    publishers: Vec<Publisher>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publisher {
    slot: String,
    by: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    title: String,
    updated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<Vec<Preview>>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    label: String,
    tone: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent: Option<u8>,
}
#[derive(Serialize)]
struct Entry {
    id: String,
    by: String,
    #[serde(flatten)]
    card: Manifest,
    #[serde(skip)]
    html: Bytes,
}
struct Slot {
    channel: String,
    prefix: String,
    by: String,
    dir: File,
}
struct Store {
    channels: HashSet<String>,
    slots: Vec<Slot>,
    dev: u64,
}

fn fd(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn pin(path: &Path, flags: i32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | flags)
        .open(path)
}

fn directory(parent: &File, name: &str, dev: u64) -> Result<File> {
    let dir = pin(&fd(parent).join(name), libc::O_DIRECTORY)?;
    ensure!(dir.metadata()?.dev() == dev, "cross-device directory");
    Ok(dir)
}

// Verify the pinned inode before opening it for data: no path race or FIFO/device read.
fn record(path: &Path, dev: u64) -> Result<(Stamp, File)> {
    let f = pin(path, libc::O_PATH)?;
    let m = f.metadata()?;
    let regular = m.is_file() && m.dev() == dev && m.nlink() == 1;
    ensure!(regular, "not a private regular file");
    let stamp = (
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    );
    Ok((stamp, f))
}

fn read(file: &File, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(fd(file))?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "Dashboard input too large");
    Ok(bytes)
}

fn token(s: &str) -> bool {
    let letter = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    s.len() <= 48
        && s.bytes().next().is_some_and(letter)
        && s.bytes().all(|b| letter(b) || b == b'-')
}

// Match raw markup even in comments or noscript; the sandbox cannot prevent speculative connections.
fn forbidden_markup(html: &str) -> bool {
    html.split('<').skip(1).any(|tail| {
        let after = |name: &str| {
            let (prefix, rest) = tail.split_at_checked(name.len())?;
            prefix.eq_ignore_ascii_case(name).then_some(rest)
        };
        after("link").is_some()
            || after("math").is_some()
            || ["a", "area"].iter().any(|tag| {
                after(tag)
                    .and_then(|rest| rest.as_bytes().first())
                    .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
            })
    })
}

fn text(s: &str, limit: usize) -> bool {
    !s.is_empty() && s.len() <= limit && !s.chars().any(char::is_control)
}

fn manifest(line: &str) -> Result<Manifest> {
    let card: Manifest = serde_json::from_str(line)?;
    let valid = text(&card.title, 96) && card.updated_at <= 253_402_300_799_999;
    ensure!(valid, "bad Dashboard title/time");
    let preview_valid = card.preview.as_ref().is_none_or(|rows| {
        rows.len() <= 4
            && rows.iter().all(|row| {
                text(&row.label, 48)
                    && row.percent.unwrap_or(0) <= 100
                    && matches!(row.tone.as_str(), "done" | "active" | "neutral")
            })
    });
    ensure!(preview_valid, "bad Dashboard preview");
    Ok(card)
}

// Upload and notification directories may not exist until startup creates them.
fn intended_root(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(real) => return Ok(real.join(path.strip_prefix(ancestor)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                ensure!(
                    ancestor.file_name().is_some() && !ancestor.is_symlink(),
                    "unresolved root: {}",
                    path.display()
                );
            }
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("unresolved root: {}", path.display())
}

pub(crate) fn check_roots(dir: &Path, others: Vec<PathBuf>) -> Result<()> {
    let dir = intended_root(dir)?;
    for other in others {
        let other = intended_root(&other)?;
        ensure!(
            !dir.starts_with(&other) && !other.starts_with(&dir),
            "overlapping Dashboard root: {} and {}",
            dir.display(),
            other.display()
        );
    }
    Ok(())
}

impl Store {
    fn open(dir: PathBuf) -> Result<Self> {
        let canonical = dir.canonicalize()?;
        ensure!(
            dir.as_os_str() == canonical.as_os_str(),
            "noncanonical root"
        );
        let root = pin(&dir, libc::O_DIRECTORY)?;
        ensure!(fs::read_link(fd(&root))? == dir, "Dashboard root changed");
        let dev = root.metadata()?.dev();
        let (_, map) = record(&fd(&root).join("catalog.json"), dev)?;
        let Catalog { channels } = serde_json::from_slice(&read(&map, CATALOG)?)?;
        let (mut ids, mut folders, mut slots) = (HashSet::new(), HashSet::new(), Vec::new());
        for Channel {
            id,
            folder,
            publishers,
        } in channels
        {
            ensure!(text(&id, 512) && ids.insert(id.clone()), "bad channel ID");
            ensure!(
                token(&folder) && folders.insert(folder.clone()),
                "bad folder"
            );
            if publishers.is_empty() {
                continue;
            }
            let folder = directory(&root, &folder, dev)?;
            let mut names = HashSet::new();
            for Publisher { slot, by } in publishers {
                ensure!(slots.len() < 64 && text(&by, 96), "bad publisher grant");
                let valid = slot.len() <= 16 && token(&slot) && !slot.contains('-');
                ensure!(valid, "bad publisher slot");
                ensure!(names.insert(slot.clone()), "duplicate publisher slot");
                let dir = directory(&folder, &slot, dev)?;
                slots.push(Slot {
                    channel: id.clone(),
                    prefix: format!("{slot}--"),
                    by,
                    dir,
                });
            }
        }
        Ok(Self {
            channels: ids,
            slots,
            dev,
        })
    }

    fn discover(&self) -> Result<Index> {
        let (mut found, mut counts, mut seen) = (Index::new(), HashMap::new(), 0);
        for (n, slot) in self.slots.iter().enumerate() {
            let dir = fd(&slot.dir);
            for entry in fs::read_dir(&dir)? {
                seen += 1;
                ensure!(seen <= 256, "too many Dashboard directory entries");
                let name = entry?.file_name();
                let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".page")) else {
                    continue;
                };
                if id.starts_with('.') {
                    continue;
                }
                let count = counts.entry(&slot.channel).or_insert(0);
                ensure!(found.len() < 64 && *count < 20, "too many Dashboard pages");
                let valid = id.len() <= 48 && id.strip_prefix(&slot.prefix).is_some_and(token);
                ensure!(valid, "bad page ID");
                *count += 1;
                found.insert((n, id.into()), record(&dir.join(name), self.dev)?);
            }
        }
        Ok(found)
    }

    fn scan(&self, old: Option<&Stamps>) -> Scan {
        self.scan_from(self.discover()?, old)
    }

    fn scan_from(&self, found: Index, old: Option<&Stamps>) -> Scan {
        let stamps: Stamps = found
            .iter()
            .map(|(key, (stamp, _))| (key.clone(), *stamp))
            .collect();
        if old == Some(&stamps) {
            return Ok(None);
        }
        let mut snapshot: Snapshot = self
            .channels
            .iter()
            .map(|id| (id.clone(), Vec::new()))
            .collect();
        let mut left = TOTAL;
        for ((slot, id), (_, file)) in found {
            let slot = self.slots.get(slot).context("unknown Dashboard slot")?;
            let bytes = String::from_utf8(read(&file, MANIFEST + 1 + PAGE.min(left))?)?;
            let (line, html) = bytes
                .split_once('\n')
                .context("missing Dashboard manifest")?;
            ensure!(
                line.len() <= MANIFEST && html.len() <= PAGE.min(left),
                "Dashboard page too large"
            );
            ensure!(
                !forbidden_markup(html),
                "Dashboard link markup and MathML are not allowed"
            );
            let pages = snapshot
                .get_mut(&slot.channel)
                .context("unknown Dashboard channel")?;
            // Protected unique slots and the ID prefix make page IDs unique within a channel.
            pages.push(Entry {
                id,
                by: slot.by.clone(),
                card: manifest(line)?,
                html: Bytes::copy_from_slice(html.as_bytes()),
            });
            left -= html.len();
        }
        for pages in snapshot.values_mut() {
            pages.sort_unstable_by(|a, b| {
                (Reverse(a.card.updated_at), &a.id).cmp(&(Reverse(b.card.updated_at), &b.id))
            });
        }
        // Never serve a partly validated generation, including after a racing replace/remove.
        let stable = self
            .discover()?
            .iter()
            .map(|(k, (s, _))| (k, s))
            .eq(stamps.iter().map(|(k, s)| (k, s)));
        ensure!(stable, "Dashboard changed during scan");
        Ok(Some((stamps, snapshot)))
    }
}

#[derive(Clone)]
pub(crate) struct Dashboard {
    snapshot: watch::Receiver<Option<Snapshot>>,
    leases: Arc<Semaphore>,
}

impl Dashboard {
    pub(crate) async fn start(dir: PathBuf, stop: CancellationToken) -> Result<Self> {
        let store = Arc::new(timeout(IO, detached(move || Store::open(dir))?).await???);
        let (tx, snapshot) = watch::channel(None);
        let start = move |old: Option<Arc<Stamps>>| {
            let store = store.clone();
            detached(move || store.scan(old.as_deref()))
        };
        tokio::spawn(reload(start, tx, stop));
        Ok(Self {
            snapshot,
            leases: Arc::new(Semaphore::new(4)),
        })
    }

    pub(crate) fn routes<S: Clone + Send + Sync + 'static>(self) -> Router<S> {
        Router::new()
            .route(CATALOG_ROUTE, get(serve))
            .route("/dashboard/pages/{id}", get(serve))
            .with_state(self)
    }

    fn body(&self, channel: &str, id: Option<&str>) -> Result<Bytes, StatusCode> {
        use StatusCode as S;
        let lease = self
            .leases
            .clone()
            .try_acquire_owned()
            .map_err(|_| S::SERVICE_UNAVAILABLE)?;
        let state = self.snapshot.borrow();
        let pages = state
            .as_ref()
            .ok_or(S::SERVICE_UNAVAILABLE)?
            .get(channel)
            .ok_or(S::NOT_FOUND)?;
        let bytes = if let Some(id) = id {
            pages
                .iter()
                .find(|page| page.id == id)
                .ok_or(S::NOT_FOUND)?
                .html
                .clone()
        } else {
            let list = serde_json::to_vec(&List { pages }).map_err(|_| S::SERVICE_UNAVAILABLE)?;
            if list.len() > CATALOG {
                return Err(S::SERVICE_UNAVAILABLE);
            }
            list.into()
        };
        // Lease the bytes, not the lookup: slow clients cannot retain unbounded old bodies.
        Ok(Bytes::from_owner(Leased {
            bytes,
            _lease: lease,
        }))
    }
}

async fn reload(
    start: impl Fn(Option<Arc<Stamps>>) -> ScanJob,
    tx: watch::Sender<Option<Snapshot>>,
    stop: CancellationToken,
) {
    let mut ticks = interval(Duration::from_secs(5));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut stamps = None;
    loop {
        tokio::select! { _ = stop.cancelled() => break, _ = ticks.tick() => {} }
        let Ok(mut job) = start(stamps.clone()) else {
            tx.send_replace(None);
            stamps = None;
            continue;
        };
        match tokio::select! { _ = stop.cancelled() => break, result = timeout(IO, &mut job) => result }
        {
            Ok(Ok(Ok(Some((keys, snapshot))))) => {
                stamps = Some(Arc::new(keys));
                tx.send_replace(Some(snapshot));
            }
            Ok(Ok(Ok(None))) => (),
            result => {
                tx.send_replace(None);
                stamps = None;
                // Keep the pending job after a timeout; never spawn another behind stuck I/O.
                if result.is_err() {
                    tokio::select! { _ = stop.cancelled() => break, _ = job => {} }
                }
            }
        }
    }
}

struct Leased {
    bytes: Bytes,
    _lease: OwnedSemaphorePermit,
}
impl AsRef<[u8]> for Leased {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
#[derive(Serialize)]
struct List<'a> {
    pages: &'a [Entry],
}
#[derive(Deserialize)]
struct Scope {
    channel: String,
}

async fn serve(
    State(d): State<Dashboard>,
    uri: Uri,
    headers: HeaderMap,
    Query(scope): Query<Scope>,
) -> Response {
    let id = uri.path().strip_prefix(PREFIX);
    let exact = |name, value| single_match(&headers, name, &HeaderValue::from_static(value));
    if id.is_some()
        && !(exact("sec-fetch-dest", "iframe") && exact("sec-fetch-site", "same-origin"))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let bytes = match d.body(&scope.channel, id) {
        Ok(bytes) => bytes,
        Err(status) => return status.into_response(),
    };
    let mime = if id.is_some() {
        "text/html; charset=utf-8"
    } else {
        "application/json"
    };
    let permissions =
        "camera=(), microphone=(), geolocation=(), clipboard-read=(), clipboard-write=()";
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_SECURITY_POLICY, POLICY),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::HeaderName::from_static("x-dns-prefetch-control"),
                "off",
            ),
            (
                header::HeaderName::from_static("permissions-policy"),
                permissions,
            ),
        ],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn store(channels: usize) -> (TempDir, Store) {
        let root = tempfile::tempdir().unwrap();
        let mut grants = Vec::new();
        for n in 0..channels {
            let folder = format!("p{n}");
            fs::create_dir_all(root.path().join(&folder).join("worker")).unwrap();
            grants.push(json!({"id":folder,"folder":folder,"publishers":[{"slot":"worker","by":"demo/worker"}]}));
        }
        fs::write(
            root.path().join("catalog.json"),
            json!({"channels":grants}).to_string(),
        )
        .unwrap();
        let store = Store::open(root.path().canonicalize().unwrap()).unwrap();
        (root, store)
    }

    fn page(root: &TempDir, channel: usize, id: usize, size: usize) -> PathBuf {
        let path = root
            .path()
            .join(format!("p{channel}/worker/worker--{id}.page"));
        fs::write(
            &path,
            format!(
                "{{\"title\":\"Example\",\"updated_at\":1}}\n{}",
                "x".repeat(size)
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn invalid_roots_and_selected_files_are_refused() {
        let (root, s) = store(1);
        let canonical = root.path().canonicalize().unwrap();
        assert!(Store::open(canonical.join(".")).is_err());
        assert!(check_roots(&canonical, vec![canonical.join("p0")]).is_err());
        assert!(check_roots(&canonical, vec![canonical.parent().unwrap().into()]).is_err());
        let path = page(&root, 0, 0, 1);
        let decoy = root.path().join("other");
        fs::hard_link(&path, &decoy).unwrap();
        assert!(s.scan(None).is_err());
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(s.scan(None).is_err());
        fs::remove_dir(&path).unwrap();
        fs::write(
            &path,
            b"{\"title\":\"Claim\",\"updated_at\":1,\"by\":\"owner\"}\nBody",
        )
        .unwrap();
        assert!(s.scan(None).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&decoy, &path).unwrap();
        let (stamps, _) = s.scan(None).unwrap().unwrap();
        assert!(s.scan(Some(&stamps)).unwrap().is_none());
    }

    #[test]
    fn link_and_math_markup_withhold_candidate_but_static_html_and_svg_are_allowed() {
        let (root, s) = store(1);
        let path = page(&root, 0, 0, 0);
        let stage = root.path().join("p0/worker/.next");
        let publish = |html: &str| {
            fs::write(
                &stage,
                format!("{{\"title\":\"Example\",\"updated_at\":1}}\n{html}"),
            )
            .unwrap();
            fs::rename(&stage, &path).unwrap();
        };
        let allowed = concat!(
            "<meta charset=utf-8><meta name=viewport><article><aside><abbr>OK</abbr></aside>",
            "<address>Here</address><audio controls></audio><area-chart></area-chart></article>",
            "<svg><defs><linearGradient id='base'/><linearGradient id='g' href='#base'/>",
            "<circle id='dot' r='1'/></defs><use href='#dot' fill='url(#g)'/>",
            "<image href='data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw=='/></svg>"
        );
        publish(allowed);
        let (stamps, snapshot) = s.scan(None).unwrap().unwrap();
        assert_eq!(snapshot["p0"][0].html, allowed);
        let mut accepted = Vec::new();
        for html in [
            "<LINK>",
            "<noscript><LiNk></noscript>",
            "<!-- <link -->",
            "<A HREF='#here'>",
            "<map><ArEa\thref='#here'></map>",
            "<svg><a\nhref='#here'/></svg>",
            "<svg><a\rxlink:href='#here'/></svg>",
            "<noscript><a\x0chref='#here'></noscript>",
            "<a/>",
            "<a>",
            "<AREA/>",
            "<area>",
            "<MaTh><mi href='#here'>x</mi></MaTh>",
            "<!-- <math-example -->",
        ] {
            publish(html);
            if s.scan(Some(&stamps)).is_ok() {
                accepted.push(html);
            }
        }
        assert!(accepted.is_empty(), "unexpectedly accepted {accepted:?}");
    }

    #[test]
    fn first_byte_and_entry_over_snapshot_limits_fail() {
        let (root, s) = store(4);
        for n in 0..32 {
            page(&root, n / 16, n % 16, 256 * 1024);
        }
        assert!(s.scan(None).is_ok());
        let over = page(&root, 1, 16, 1);
        assert!(s.scan(None).is_err());
        fs::remove_file(over).unwrap();
        for n in 0..64 {
            page(&root, n / 16, n % 16, 0);
        }
        assert!(s.scan(None).is_ok());
        let over = page(&root, 0, 16, 0);
        assert!(s.scan(None).is_err());
        fs::remove_file(over).unwrap();
        for n in 16..20 {
            fs::remove_file(
                root.path()
                    .join(format!("p1/worker/worker--{}.page", n - 16)),
            )
            .unwrap();
            page(&root, 0, n, 0);
        }
        assert!(s.scan(None).is_ok());
        let over = page(&root, 0, 20, 0);
        assert!(s.scan(None).is_err());
        fs::remove_file(over).unwrap();
        for n in 0..192 {
            fs::write(root.path().join(format!("p0/worker/.stage{n}")), b"").unwrap();
        }
        assert!(s.scan(None).is_ok());
        fs::write(root.path().join("p0/worker/.extra"), b"").unwrap();
        assert!(s.scan(None).is_err());
    }

    #[test]
    fn replaced_after_inventory_does_not_commit_pinned_old_bytes() {
        let (root, s) = store(1);
        let path = page(&root, 0, 0, 1);
        let pinned = s.discover().unwrap();
        let stage = path.with_file_name(".stage");
        fs::write(&stage, b"{\"title\":\"Replacement\",\"updated_at\":2}\nnew").unwrap();
        fs::rename(stage, path).unwrap();
        assert!(s.scan_from(pinned, None).is_err());
        let (_, next) = s.scan(None).unwrap().unwrap();
        assert_eq!(next["p0"][0].html, "new");
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_withholds_snapshot_and_waits_for_held_scan() {
        use futures_util::poll;
        use tokio::sync::{mpsc, oneshot};
        let (started, mut starts) = mpsc::unbounded_channel();
        let start = move |_| {
            let (finish, job) = oneshot::channel();
            started.send(finish).unwrap();
            Ok(job)
        };
        let (tx, mut state) = watch::channel(Some(Snapshot::new()));
        let stop = CancellationToken::new();
        let mut task = Box::pin(reload(start, tx, stop.clone()));
        // Poll the actual reload loop ourselves: absence is checked only after
        // it has processed every ready timer/completion, not after a scheduler yield.
        assert!(poll!(task.as_mut()).is_pending());
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(poll!(task.as_mut()).is_pending());
        let held = starts.try_recv().unwrap();
        tokio::time::advance(IO).await;
        assert!(poll!(task.as_mut()).is_pending());
        assert!(state.borrow_and_update().is_none());
        tokio::time::advance(IO * 3).await;
        assert!(poll!(task.as_mut()).is_pending());
        assert!(matches!(
            starts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(held.send(Ok(Some((vec![], Snapshot::new())))).is_ok());
        assert!(poll!(task.as_mut()).is_pending());
        assert!(!state.has_changed().unwrap(), "late scan was published");
        let fresh = starts.try_recv().unwrap();
        assert!(fresh.send(Ok(Some((vec![], Snapshot::new())))).is_ok());
        assert!(poll!(task.as_mut()).is_pending());
        assert!(state.borrow_and_update().is_some());
        stop.cancel();
        task.await;
    }

    #[test]
    fn lease_follows_bytes_across_snapshot_changes() {
        let (root, store) = store(1);
        page(&root, 0, 0, 1);
        let (_, old) = store.scan(None).unwrap().unwrap();
        let (tx, snapshot) = watch::channel(Some(old));
        let d = Dashboard {
            snapshot,
            leases: Arc::new(Semaphore::new(4)),
        };
        let mut held = (0..4)
            .map(|_| d.body("p0", Some("worker--0")).unwrap())
            .collect::<Vec<_>>();
        fs::write(
            root.path().join("p0/worker/.next"),
            b"{\"title\":\"New\",\"updated_at\":2}\nNew",
        )
        .unwrap();
        fs::rename(
            root.path().join("p0/worker/.next"),
            root.path().join("p0/worker/worker--0.page"),
        )
        .unwrap();
        let (_, new) = store.scan(None).unwrap().unwrap();
        tx.send_replace(Some(new));
        assert_eq!(d.body("p0", None), Err(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(held.pop().unwrap(), "x");
        assert_eq!(d.body("p0", Some("worker--0")).unwrap(), "New");
    }
}

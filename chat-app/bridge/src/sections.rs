//! Private sidebar layout. The bridge locks the directory inode, but reads
//! and writes by pathname. Stop the bridge before replacing or restoring
//! the sections directory.

use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{collections::HashSet, fs::File, fs::OpenOptions, io::ErrorKind};
use std::{os::fd::AsRawFd, path::PathBuf, sync::Arc};

use anyhow::{ensure, Context, Result};
use axum::extract::{DefaultBodyLimit, FromRequest, Request};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::{body::Bytes, response::Response, routing::get, Extension, Router};
use serde::{Deserialize, Serialize};
use tokio::{sync::Semaphore, time::timeout};

use crate::http::{json_response, single_match};
use crate::{files::detached, notify::store, relay::IO};

pub(crate) const PATH: &str = "/settings/sections";
pub(crate) const ARCHIVE: &str = "/settings/archive";
const FILE: &str = ".sections.json";
const CAP: usize = 32 * 1024;
const MAX_REV: u64 = 9_007_199_254_740_991;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    revision: u64,
    sections: Vec<Section>,
}

#[derive(Deserialize, Serialize, Hash, PartialEq, Eq)]
#[serde(transparent)]
struct SectionId(String);

#[derive(Deserialize, Serialize, Hash, PartialEq, Eq)]
#[serde(transparent)]
struct ConversationId(String);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Section {
    id: SectionId,
    name: String,
    channels: Vec<ConversationId>,
}

fn uuid_v4(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            14 => b == b'4',
            19 => matches!(b, b'8' | b'9' | b'a' | b'b'),
            _ => b.is_ascii_hexdigit() && !b.is_ascii_uppercase(),
        })
}

trait Setting: Default + Serialize + serde::de::DeserializeOwned + Send + 'static {
    const FILE: &'static str;
    fn revision(&mut self) -> &mut u64;
    fn valid(&self) -> bool;
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    revision: u64,
    archived: Vec<ConversationId>,
}

fn valid_key(id: &ConversationId, max: usize) -> bool {
    (1..=max).contains(&id.0.len())
        && id
            .0
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/+-".contains(&b))
}

impl Setting for Archive {
    const FILE: &'static str = ".archive.json";
    fn revision(&mut self) -> &mut u64 {
        &mut self.revision
    }
    fn valid(&self) -> bool {
        let mut ids = HashSet::new();
        self.revision <= MAX_REV
            && self.archived.len() <= 200
            && self
                .archived
                .iter()
                .all(|id| valid_key(id, 131) && ids.insert(id))
    }
}

impl Setting for Layout {
    const FILE: &'static str = FILE;
    fn revision(&mut self) -> &mut u64 {
        &mut self.revision
    }
    fn valid(&self) -> bool {
        let (mut ids, mut names, mut all) = (HashSet::new(), HashSet::new(), HashSet::new());
        if self.revision > MAX_REV || self.sections.len() > 16 {
            return false;
        }
        self.sections.iter().all(|Section { id, name, channels }| {
            let plain = |c: char| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}');
            let name_ok = (1..=64).contains(&name.len()) && name.trim() == name;
            uuid_v4(&id.0)
                && ids.insert(id)
                && name_ok
                && names.insert(name)
                && name.chars().all(plain)
                && channels.len() <= 128
                && channels.iter().all(|c| valid_key(c, 80) && all.insert(c))
        }) && all.len() <= 256
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stored<T> {
    owner_login: String,
    layout: T,
}

pub(crate) struct Store {
    dir: PathBuf,
    owner: String,
    _lock: File,
    lane: Arc<Semaphore>,
}

fn canonical_destination(root: PathBuf) -> Result<PathBuf> {
    let absolute = std::path::absolute(root)?;
    let mut path = absolute.as_path();
    let mut missing = Vec::new();
    loop {
        match path.canonicalize() {
            Ok(mut real) => {
                real.extend(missing.into_iter().rev());
                return Ok(real);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Do not guess through a dangling link or an unresolved `..`.
                ensure!(
                    path.symlink_metadata()
                        .is_err_and(|error| error.kind() == ErrorKind::NotFound),
                    "unresolved root"
                );
                missing.push(path.file_name().context("unresolved root")?);
                path = path.parent().context("unresolved root")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

impl Store {
    pub(crate) async fn prepare(
        dir: PathBuf,
        roots: Vec<PathBuf>,
        owner: String,
    ) -> Result<Arc<Self>> {
        let open = detached(move || Self::open(dir, roots, owner))?;
        Ok(Arc::new(timeout(IO, open).await???))
    }

    fn open(dir: PathBuf, roots: Vec<PathBuf>, owner: String) -> Result<Self> {
        ensure!(
            dir.canonicalize()?.as_os_str() == dir.as_os_str(),
            "noncanonical directory"
        );
        for root in roots {
            let root = canonical_destination(root)?;
            ensure!(
                !(dir.starts_with(&root) || root.starts_with(&dir)),
                "overlapping root"
            );
        }
        let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
        let lock = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&dir)?;
        let meta = lock.metadata()?;
        // SAFETY: geteuid takes no arguments; lock owns a valid directory fd.
        ensure!(
            meta.mode() & 0o777 == 0o700 && meta.uid() == unsafe { libc::geteuid() },
            "not private"
        );
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "already in use"
        );
        let store = Self {
            dir,
            owner,
            _lock: lock,
            lane: Arc::new(Semaphore::new(1)),
        };
        if store.load()?.is_none() {
            store.save(&Stored {
                owner_login: store.owner.clone(),
                layout: Layout::default(),
            })?;
        }
        Ok(store)
    }

    fn load(&self) -> Result<Option<Stored<Layout>>> {
        self.read()
    }

    fn read<T: Setting>(&self) -> Result<Option<Stored<T>>> {
        store::load(&self.dir.join(T::FILE), CAP)?
            .map(|bytes| {
                let file: Stored<T> = serde_json::from_slice(&bytes)?;
                ensure!(
                    file.owner_login == self.owner && file.layout.valid(),
                    "invalid sections"
                );
                Ok(file)
            })
            .transpose()
    }

    fn save<T: Setting>(&self, stored: &Stored<T>) -> Result<()> {
        let data = serde_json::to_vec(stored)?;
        ensure!(data.len() <= CAP, "sections exceed cap");
        store::save(&self.dir, T::FILE, &data)
    }

    async fn run<T: Send + 'static>(
        self: Arc<Self>,
        job: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        timeout(IO, async move {
            let permit = self.lane.clone().acquire_owned().await?;
            let work = detached(move || {
                let _permit = permit;
                job(&self)
            })?;
            work.await?
        })
        .await?
    }

    fn transact<T: Setting>(&self, replacement: Option<T>) -> Result<(StatusCode, String)> {
        let mut file = match self.read::<T>()? {
            Some(file) => file,
            None if T::FILE == Archive::FILE => Stored {
                owner_login: self.owner.clone(),
                layout: T::default(),
            },
            None => anyhow::bail!("missing sections"),
        };
        let mut status = StatusCode::OK;
        if let Some(mut next) = replacement {
            let rev = next.revision();
            if rev == file.layout.revision() {
                ensure!(*rev < MAX_REV, "revision exhausted");
                *rev += 1;
                file.layout = next;
                self.save(&file)?;
            } else {
                status = StatusCode::CONFLICT;
            }
        }
        Ok((status, serde_json::to_string(&file.layout)?))
    }
}

pub(crate) fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route(PATH, get(handle::<Layout>).put(handle::<Layout>))
        .route(ARCHIVE, get(handle::<Archive>).put(handle::<Archive>))
        .layer(DefaultBodyLimit::max(CAP))
}

fn error(status: StatusCode, code: &str) -> Response {
    json_response(status, format!(r#"{{"error":"{code}"}}"#))
}

async fn handle<T: Setting>(slot: Option<Extension<Option<Arc<Store>>>>, req: Request) -> Response {
    let store = match slot {
        None => return error(StatusCode::NOT_FOUND, "disabled"),
        Some(Extension(None)) => return error(StatusCode::SERVICE_UNAVAILABLE, "store"),
        Some(Extension(Some(store))) => store,
    };
    let mut layout = None;
    if req.method() == Method::PUT {
        let json = HeaderValue::from_static("application/json");
        if !single_match(req.headers(), "content-type", &json) {
            return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "type");
        }
        let bytes = match Bytes::from_request(req, &()).await {
            Ok(bytes) => bytes,
            Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return error(e.status(), "size")
            }
            Err(_) => return error(StatusCode::BAD_REQUEST, "layout"),
        };
        match serde_json::from_slice::<T>(&bytes) {
            Ok(valid) if valid.valid() => layout = Some(valid),
            _ => return error(StatusCode::BAD_REQUEST, "layout"),
        }
    }
    match store.run(move |s| s.transact(layout)).await {
        Ok((status, data)) => json_response(status, data),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "store"),
    }
}

#[cfg(test)]
#[path = "sections_tests.rs"]
mod tests;

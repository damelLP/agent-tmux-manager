use std::{
    collections::{HashSet, VecDeque},
    fs::{self, DirBuilder, File, OpenOptions},
    io::ErrorKind,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::PathBuf,
    sync::Arc,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{watch, Semaphore},
    time::{timeout, timeout_at, Instant},
};

use crate::{dashboard::check_roots, files::detached, notify::store, relay::IO};

use super::{
    guard::Url,
    page::{Page, MAX_DESCRIPTION, MAX_SITE, MAX_TITLE},
};

const FILE: &str = ".previews.json";
const MAX_POSTS: usize = 500;
const CAP: usize = 256 * 1024;
pub(super) const MAX_LINKS: usize = 3;

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub(super) struct PostId(pub(super) String);

impl PostId {
    pub(super) fn valid(&self) -> bool {
        (1..=128).contains(&self.0.len())
            && self
                .0
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Card {
    pub(super) url: String,
    pub(super) site: String,
    pub(super) title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) description: Option<String>,
    pub(super) fetched_at: u64,
}

impl Card {
    pub(super) fn new(url: String, page: Page, fetched_at: u64) -> Self {
        Self {
            url,
            site: page.site,
            title: page.title,
            description: page.description,
            fetched_at,
        }
    }

    fn valid(&self) -> bool {
        let text = |s: &str, limit| {
            !s.is_empty() && s.chars().count() <= limit && !s.chars().any(char::is_control)
        };
        text(&self.site, MAX_SITE)
            && text(&self.title, MAX_TITLE)
            && self
                .description
                .as_deref()
                .is_none_or(|s| text(s, MAX_DESCRIPTION))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Record {
    Listed(String), // Legacy on-disk listing; never survives a restart.
    Ready(Card),
    Removed(String),
}

impl Record {
    fn url(&self) -> &str {
        match self {
            Self::Ready(card) => &card.url,
            Self::Listed(url) | Self::Removed(url) => url,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Post {
    id: PostId,
    records: Vec<Record>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Data {
    owner: String,
    posts: VecDeque<Post>,
}

impl Data {
    fn empty(owner: String) -> Self {
        Self {
            owner,
            posts: VecDeque::new(),
        }
    }

    fn records(&self, post: &PostId) -> &[Record] {
        self.posts
            .iter()
            .find(|row| row.id == *post)
            .map_or(&[], |row| &row.records)
    }

    pub(super) fn contains(&self, post: &PostId, url: &str) -> bool {
        self.records(post).iter().any(|record| record.url() == url)
    }

    pub(super) fn cards(&self, post: &PostId) -> Vec<Card> {
        self.records(post)
            .iter()
            .filter_map(|record| match record {
                Record::Ready(card) => Some(card.clone()),
                Record::Removed(_) | Record::Listed(_) => None,
            })
            .collect()
    }

    pub(super) fn set(&mut self, post: PostId, urls: &[String], addition: Option<Card>) -> bool {
        self.merge(post, urls, addition.filter(Card::valid).map(Record::Ready))
    }

    pub(super) fn dismiss(&mut self, post: PostId, url: String, listed: &[String]) -> bool {
        self.remove(&post, &url)
            || (listed.contains(&url) && self.merge(post, listed, Some(Record::Removed(url))))
    }

    fn merge(&mut self, post: PostId, urls: &[String], mut addition: Option<Record>) -> bool {
        let old = self.records(&post);
        let next: Vec<_> = urls
            .iter()
            .filter_map(|url| {
                old.iter()
                    .find(|record| record.url() == url)
                    .cloned()
                    .or_else(|| addition.take_if(|record| record.url() == url))
            })
            .collect();
        if next == old {
            return false;
        }
        if next.is_empty() {
            self.posts.retain(|row| row.id != post);
        } else if let Some(row) = self.posts.iter_mut().find(|row| row.id == post) {
            row.records = next;
        } else {
            self.posts.push_back(Post {
                id: post,
                records: next,
            });
        }
        true
    }

    fn remove(&mut self, post: &PostId, url: &str) -> bool {
        let record = self
            .posts
            .iter_mut()
            .find(|row| row.id == *post)
            .and_then(|row| row.records.iter_mut().find(|record| record.url() == url));
        if let Some(record @ Record::Ready(_)) = record {
            *record = Record::Removed(url.into());
            return true;
        }
        false
    }

    fn valid(&self, owner: &str) -> bool {
        let mut ids = HashSet::new();
        self.owner == owner
            && self.posts.len() <= MAX_POSTS
            && self.posts.iter().all(|row| {
                let mut urls = HashSet::new();
                row.id.valid()
                    && ids.insert(&row.id)
                    && (1..=MAX_LINKS).contains(&row.records.len())
                    && row.records.iter().all(|record| urls.insert(record.url()))
            })
    }

    fn clean(&mut self, own_host: &str) -> usize {
        let mut removed = 0;
        self.posts.retain_mut(|row| {
            let before = row.records.len();
            row.records.retain(|record| {
                !matches!(record, Record::Listed(_))
                    && Url::parse(record.url(), own_host).is_some()
                    && !matches!(record, Record::Ready(card) if !card.valid())
            });
            removed += before - row.records.len();
            !row.records.is_empty()
        });
        removed
    }

    fn encode(&mut self) -> Result<Vec<u8>> {
        while self.posts.len() > MAX_POSTS {
            self.posts.pop_front();
        }
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() <= CAP {
            return Ok(bytes);
        }
        let mut size = bytes.len();
        while size > CAP {
            let oldest = self
                .posts
                .pop_front()
                .context("preview metadata exceeds cap")?;
            let removed = serde_json::to_vec(&oldest)?.len() + usize::from(!self.posts.is_empty());
            size = size.checked_sub(removed).context("preview size mismatch")?;
        }
        Ok(serde_json::to_vec(self)?)
    }
}

pub(super) struct Store {
    _lock: File,
    dir: PathBuf,
    data: watch::Sender<Arc<Data>>,
    writer: Arc<Semaphore>,
}

impl Store {
    pub(super) async fn prepare(
        dir: PathBuf,
        roots: Vec<PathBuf>,
        owner: String,
        own_host: String,
    ) -> Result<Arc<Self>> {
        let job = detached(move || Self::open(dir, roots, owner, &own_host))?;
        Ok(Arc::new(timeout(IO, job).await???))
    }

    fn open(dir: PathBuf, roots: Vec<PathBuf>, owner: String, own_host: &str) -> Result<Self> {
        let (lock, pinned) =
            Self::directory(dir, roots).context("use a private directory outside served roots")?;
        let data = Self::read_data(&pinned, owner, own_host)
            .with_context(|| format!("check preview store file {FILE}"))?;
        Ok(Self {
            _lock: lock,
            dir: pinned,
            data: watch::Sender::new(Arc::new(data)),
            writer: Arc::new(Semaphore::new(1)),
        })
    }

    fn directory(dir: PathBuf, roots: Vec<PathBuf>) -> Result<(File, PathBuf)> {
        check_roots(&dir, roots)?;
        match DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let lock = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir)?;
        let meta = lock.metadata()?;
        // SAFETY: geteuid takes no arguments; flock is on the owned directory fd.
        ensure!(
            meta.mode() & 0o777 == 0o700 && meta.uid() == unsafe { libc::geteuid() },
            "preview directory is not private"
        );
        ensure!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            "preview directory in use"
        );
        let pinned = PathBuf::from(format!("/proc/self/fd/{}", lock.as_raw_fd()));
        ensure!(
            fs::read_link(&pinned)? == dir.canonicalize()?,
            "preview directory changed"
        );
        Ok((lock, pinned))
    }

    fn read_data(pinned: &std::path::Path, owner: String, own_host: &str) -> Result<Data> {
        if let Some(bytes) = store::load(&pinned.join(FILE), CAP)? {
            let mut data: Data = serde_json::from_slice(&bytes)?;
            ensure!(data.valid(&owner), "invalid preview store");
            let removed = data.clean(own_host);
            if removed != 0 {
                store::save(pinned, FILE, &data.encode()?)?;
                eprintln!("Chat previews: dropped {removed} stored records");
            }
            Ok(data)
        } else {
            let mut data = Data::empty(owner);
            store::save(pinned, FILE, &data.encode()?)?;
            Ok(data)
        }
    }

    pub(super) fn snapshot(&self) -> Arc<Data> {
        self.data.borrow().clone()
    }

    pub(super) async fn update(
        self: &Arc<Self>,
        deadline: Instant,
        change: impl FnOnce(&mut Data) -> bool + Send + 'static,
    ) -> Result<()> {
        let permit = timeout_at(deadline, self.writer.clone().acquire_owned()).await??;
        ensure!(Instant::now() < deadline, "preview write deadline");
        let store = self.clone();
        let job = detached(move || {
            let _permit = permit;
            store.transact(change)
        })?;
        timeout_at(deadline, job).await??
    }

    fn transact(&self, change: impl FnOnce(&mut Data) -> bool) -> Result<()> {
        let mut next = (*self.snapshot()).clone();
        if change(&mut next) {
            store::save(&self.dir, FILE, &next.encode()?)?;
            self.data.send_replace(Arc::new(next));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;

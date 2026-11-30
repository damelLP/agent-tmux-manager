use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, Mutex, OwnedSemaphorePermit, Semaphore},
    time::{sleep_until, timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{
    guard::Url,
    page::Page,
    resolver,
    store::{Card, PostId, Store},
};

pub(super) const REQUEST: Duration = Duration::from_secs(10);
const WINDOW: Duration = Duration::from_secs(60);
const BACKOFF: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct Limits {
    attempts: VecDeque<Instant>,
    same_post: HashMap<PostId, Weak<Mutex<()>>>,
    listed: HashMap<PostId, Weak<[String]>>,
    failures: HashMap<String, Instant>,
}

impl Limits {
    fn admit(&mut self, post: &PostId, now: Instant) -> Option<Arc<Mutex<()>>> {
        self.attempts
            .retain(|at| now.saturating_duration_since(*at) < WINDOW);
        if self.attempts.len() >= 10 {
            return None;
        }
        self.attempts.push_back(now);
        self.same_post.retain(|_, lane| lane.strong_count() != 0);
        self.listed.retain(|_, links| links.strong_count() != 0);
        if let Some(lane) = self.same_post.get(post).and_then(Weak::upgrade) {
            return Some(lane);
        }
        let lane = Arc::new(Mutex::new(()));
        self.same_post.insert(post.clone(), Arc::downgrade(&lane));
        Some(lane)
    }

    fn suppressed(&mut self, url: &str, now: Instant) -> bool {
        self.failures
            .retain(|_, at| now.saturating_duration_since(*at) < BACKOFF);
        self.failures.contains_key(url)
    }
}

type FuturePage = Pin<Box<dyn Future<Output = Option<Page>> + Send>>;
type Get = dyn Fn(String, CancellationToken, OwnedSemaphorePermit) -> FuturePage + Send + Sync;
type Clock = dyn Fn() -> Instant + Send + Sync;
type Log = dyn Fn(&str) + Send + Sync;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Rate,
    Store,
}

pub(crate) struct Previews {
    pub(super) store: Arc<Store>,
    own_host: String,
    stop: CancellationToken,
    get: Box<Get>,
    now: Box<Clock>,
    log: Box<Log>,
    limits: Mutex<Limits>,
    slots: Arc<Semaphore>,
}

impl Previews {
    pub(crate) async fn prepare(
        dir: PathBuf,
        roots: Vec<PathBuf>,
        owner: String,
        own_host: String,
        stop: CancellationToken,
    ) -> anyhow::Result<Arc<Self>> {
        let store = Store::prepare(dir, roots, owner, own_host.clone()).await?;
        let host = own_host.clone();
        Ok(Self::new(
            store,
            own_host,
            stop,
            move |url, stop, slot| {
                let host = host.clone();
                async move { resolver::page(&url, &host, &stop, slot).await }
            },
            Instant::now,
            |line| eprintln!("{line}"),
        ))
    }

    pub(super) fn new<F: Future<Output = Option<Page>> + Send + 'static>(
        store: Arc<Store>,
        own_host: String,
        stop: CancellationToken,
        get: impl Fn(String, CancellationToken, OwnedSemaphorePermit) -> F + Send + Sync + 'static,
        now: impl Fn() -> Instant + Send + Sync + 'static,
        log: impl Fn(&str) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            own_host,
            stop,
            get: Box::new(move |url, stop, slot| Box::pin(get(url, stop, slot))),
            now: Box::new(now),
            log: Box::new(log),
            limits: Mutex::new(Limits::default()),
            slots: Arc::new(Semaphore::new(2)),
        })
    }

    pub(super) async fn set(
        self: &Arc<Self>,
        post: PostId,
        urls: Vec<String>,
        deadline: Instant,
    ) -> Result<Vec<Card>, Failure> {
        let lane = self
            .limits
            .lock()
            .await
            .admit(&post, (self.now)())
            .ok_or(Failure::Rate)?;
        let _post_guard = timeout_at(deadline, lane.lock_owned())
            .await
            .map_err(|_| Failure::Store)?;
        let mut unique = HashSet::new();
        let urls: Arc<[String]> = urls
            .into_iter()
            .filter(|url| self.acceptable(url) && unique.insert(url.clone()))
            .collect();
        // Only this request owns its listing. Returning or dropping the future retires it
        // immediately, even if a writer or a cancelled child is still finishing.
        self.limits
            .lock()
            .await
            .listed
            .insert(post.clone(), Arc::downgrade(&urls));
        let stop = self.stop.child_token();
        let cancel_on_drop = stop.clone().drop_guard();
        self.persist(&post, &urls, None, deadline).await?;
        let (send, mut cards) = mpsc::unbounded_channel();
        let snapshot = self.store.snapshot();
        for url in urls
            .iter()
            .filter(|url| !snapshot.contains(&post, url))
            .cloned()
        {
            let (this, send, stop) = (self.clone(), send.clone(), stop.clone());
            // Even if the requester goes away, this task holds its slot through child cleanup.
            tokio::spawn(async move {
                if let Some(card) = this.fetch_one(url, deadline, stop).await {
                    let _ = send.send(card);
                }
            });
        }
        drop(send);
        loop {
            let card = tokio::select! {
                biased;
                () = sleep_until(deadline) => break,
                () = stop.cancelled() => break,
                card = cards.recv() => card,
            };
            let Some(card) = card else { break };
            if let Err(error) = self.persist(&post, &urls, Some(card), deadline).await {
                if Instant::now() >= deadline {
                    break;
                }
                return Err(error);
            }
        }
        // Each fetch observes the same deadline. Only an abandoned request (or an early
        // store error) signals disconnect, so a deadline is not mistaken for client cancellation.
        cancel_on_drop.disarm();
        Ok(self.store.snapshot().cards(&post))
    }

    pub(super) fn acceptable(&self, url: &str) -> bool {
        Url::parse(url, &self.own_host).is_some()
    }

    pub(super) async fn remove(
        &self,
        post: PostId,
        url: String,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        let listed = self.limits.lock().await.listed.get(&post).cloned();
        self.store
            .update(deadline, move |data| {
                let links = listed.and_then(|weak| weak.upgrade());
                data.dismiss(post, url, links.as_deref().unwrap_or_default())
            })
            .await
    }

    async fn persist(
        &self,
        post: &PostId,
        urls: &[String],
        addition: Option<Card>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let (post, urls) = (post.clone(), urls.to_vec());
        self.store
            .update(deadline, move |data| data.set(post, &urls, addition))
            .await
            .map_err(|_| Failure::Store)
    }

    async fn fetch_one(
        &self,
        url: String,
        deadline: Instant,
        stop: CancellationToken,
    ) -> Option<Card> {
        let parsed = Url::parse(&url, &self.own_host)?;
        let slot = tokio::select! {
            biased;
            () = stop.cancelled() => return None,
            lease = timeout_at(deadline, self.slots.clone().acquire_owned()) => lease.ok()?.ok()?,
        };
        if self.limits.lock().await.suppressed(&url, (self.now)())
            || Instant::now() >= deadline
            || stop.is_cancelled()
        {
            return None;
        }
        let child = stop.child_token();
        let mut get = (self.get)(url.clone(), child.clone(), slot);
        let (page, cancelled, join) = tokio::select! {
            biased;
            () = stop.cancelled() => (None, true, true),
            () = sleep_until(deadline) => { child.cancel(); (None, false, true) },
            page = &mut get => (page, false, false),
        };
        let outcome = if cancelled {
            "cancelled"
        } else if page.is_some() {
            "ok"
        } else {
            "failed"
        };
        (self.log)(&format!("Chat preview {}: {outcome}", parsed.host()));
        if !cancelled && page.is_none() {
            self.limits
                .lock()
                .await
                .failures
                .insert(url.clone(), (self.now)());
        }
        if join {
            get.await; // keep driving cancellation and reap; never accept a late page
        }
        let page = page?;
        let fetched_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Some(Card::new(url, page, fetched_at))
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;

//! Route-scoped origin tracking. ATM history IDs (not timestamps or bodies) identify WhatsApp sends.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    atm::MessageId, attachment::outbound, call::Replies, config::Route, state::write_atomic,
};

// Bound each origin set per route. Forgotten IDs follow the latest-person rule.
const MAX_ORIGIN_IDS: usize = 2048;

pub struct EchoBook {
    dir: PathBuf,
    threads: Mutex<BTreeMap<Route, Weak<ThreadEcho>>>,
}

impl EchoBook {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            threads: Mutex::default(),
        }
    }

    fn path(&self, route: &Route) -> PathBuf {
        // Same thread/binding scope as the reply cursor. A changed number or agent
        // must not inherit the original route's WhatsApp attribution.
        self.dir.join(format!(
            "echo.{}.{}@{}.json",
            route.name(),
            route.number,
            route.agent
        ))
    }

    pub fn thread(&self, route: &Route) -> Arc<ThreadEcho> {
        let mut threads = self.threads.lock().expect("echo book lock");
        if let Some(thread) = threads.get(route).and_then(Weak::upgrade) {
            return thread;
        }
        threads.retain(|_, thread| thread.strong_count() != 0);
        let path = self.path(route);
        let ledger = Ledger::load(&path);
        let thread = Arc::new(ThreadEcho {
            path,
            ledger: Mutex::new(ledger),
            sends_in_flight: watch::Sender::new(0),
        });
        threads.insert(route.clone(), Arc::downgrade(&thread));
        thread
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    sent: BTreeSet<MessageId>,
    #[serde(default)]
    chat: BTreeSet<MessageId>,
    last_person: Option<PersonOrigin>,
}

impl Ledger {
    fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(mut ledger) => {
                    // Pre-upgrade ledgers only remember the latest person origin.
                    if let Some(person) = &ledger.last_person
                        && !person.via_wa
                    {
                        remember(&mut ledger.chat, person.id);
                    }
                    return ledger;
                }
                Err(_) => {
                    eprintln!("atm-wa: ignoring unreadable WhatsApp echo record: invalid JSON")
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => eprintln!("atm-wa: ignoring unreadable WhatsApp echo record: {error}"),
        }
        Self::default()
    }
}

#[derive(Serialize, Deserialize)]
struct PersonOrigin {
    id: MessageId,
    via_wa: bool,
}

pub struct ThreadEcho {
    path: PathBuf,
    ledger: Mutex<Ledger>,
    sends_in_flight: watch::Sender<usize>,
}

struct SendInFlight<'a>(&'a watch::Sender<usize>);

impl Drop for SendInFlight<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl ThreadEcho {
    fn save(&self, ledger: &Ledger, id: MessageId) {
        let result = serde_json::to_vec(ledger)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| write_atomic(&self.path, &bytes));
        if let Err(error) = result {
            eprintln!("atm-wa: could not save WhatsApp echo record for {id}: {error:#}");
        }
    }

    pub async fn record_send(&self, send: impl Future<Output = Result<MessageId>>) -> Result<()> {
        self.sends_in_flight.send_modify(|count| *count += 1);
        let _active = SendInFlight(&self.sends_in_flight);
        let id = send.await?;
        let mut ledger = self.ledger.lock().expect("echo ledger lock");
        remember(&mut ledger.sent, id);
        // ATM accepted the message. Keep the ID in memory and let ingress dedupe
        // the WhatsApp message even if the ledger couldn't be written to disk.
        self.save(&ledger, id);
        Ok(())
    }

    async fn wait_for_attribution(&self, id: MessageId) {
        // ATM can publish a history row before `atm send` prints its id. Don't
        // classify an unknown id while an inbound send could still claim it.
        // The barrier is per route and never serializes call and text sends.
        let mut in_flight = self.sends_in_flight.subscribe();
        loop {
            let pending = *in_flight.borrow_and_update();
            if pending == 0
                || self
                    .ledger
                    .lock()
                    .expect("echo ledger lock")
                    .sent
                    .contains(&id)
            {
                return;
            }
            if in_flight.changed().await.is_err() {
                return;
            }
        }
    }

    pub async fn observe_person(&self, id: MessageId) {
        self.wait_for_attribution(id).await;
        let mut ledger = self.ledger.lock().expect("echo ledger lock");
        let via_wa = ledger.sent.contains(&id);
        let remembered = !via_wa && remember(&mut ledger.chat, id);
        // The follower can replay older person rows. Learn their origins
        // without letting them replace the most recent person message.
        let newer = ledger
            .last_person
            .as_ref()
            .is_none_or(|prior| prior.id < id);
        if newer {
            ledger.last_person = Some(PersonOrigin { id, via_wa });
        }
        if newer || remembered {
            self.save(&ledger, id);
        }
    }

    pub async fn deliver(
        &self,
        calls: &Replies,
        route: &Route,
        id: MessageId,
        reply_to: Option<MessageId>,
        text: String,
        send_chat: impl AsyncFnOnce(outbound::Reply) -> Result<()>,
    ) -> Result<()> {
        let mut reply = outbound::Reply::split(text, id);
        // Valid file/poll directives are never spoken, even when their chat echo is denied.
        if !reply.text.trim().is_empty() && calls.try_speak(route, &reply.text).await {
            reply.text.clear();
        }
        if reply.text.trim().is_empty() && reply.items.is_empty() {
            return Ok(());
        }
        if !self.should_echo(reply_to).await {
            eprintln!("atm-wa: skipping WhatsApp echo for {id}");
            return Ok(()); // Consumed, not a send failure to replay at restart.
        }
        send_chat(reply).await
    }

    #[cfg(test)]
    pub(super) fn has_sent(&self, id: MessageId) -> bool {
        self.ledger
            .lock()
            .expect("echo ledger lock")
            .sent
            .contains(&id)
    }

    async fn should_echo(&self, reply_to: Option<MessageId>) -> bool {
        if let Some(id) = reply_to {
            self.wait_for_attribution(id).await;
        }
        let ledger = self.ledger.lock().expect("echo ledger lock");
        match reply_to {
            Some(id) if ledger.sent.contains(&id) => true,
            Some(id) if ledger.chat.contains(&id) => false,
            _ => ledger
                .last_person
                .as_ref()
                .is_none_or(|origin| origin.via_wa),
        }
    }
}

// Return whether inserting this ID changed the retained set.
fn remember(ids: &mut BTreeSet<MessageId>, id: MessageId) -> bool {
    if !ids.insert(id) {
        return false;
    }
    if ids.len() > MAX_ORIGIN_IDS {
        return ids.pop_first() != Some(id);
    }
    true
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use tokio::sync::oneshot;

    use super::*;

    fn id(n: usize) -> MessageId {
        MessageId::parse(&format!("m{n}")).unwrap()
    }

    fn route() -> Route {
        Route {
            number: "201".into(),
            address: "@friend".into(),
            agent: "helper".into(),
            guest: true,
        }
    }

    #[tokio::test]
    async fn all_echo_cases_survive_restart_and_do_not_cross_route_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let route = route();
        let thread = EchoBook::new(path.clone()).thread(&route);
        assert!(
            thread.should_echo(None).await,
            "fresh thread defaults to WhatsApp"
        );
        assert!(
            thread.should_echo(Some(id(1))).await,
            "unknown parent uses the same default as no parent"
        );
        thread.record_send(ready(Ok(id(2)))).await.unwrap();
        thread.observe_person(id(2)).await;
        assert!(
            thread.should_echo(None).await,
            "WA latest permits reminders"
        );
        thread.observe_person(id(3)).await;
        assert!(
            thread.should_echo(Some(id(2))).await,
            "WA parent wins over ATM latest"
        );
        assert!(!thread.should_echo(Some(id(3))).await);
        assert!(
            !thread.should_echo(None).await,
            "ATM latest keeps reminders in ATM"
        );
        drop(thread);

        let reopened = EchoBook::new(path.clone());
        let thread = reopened.thread(&route);
        assert!(thread.should_echo(Some(id(2))).await);
        assert!(!thread.should_echo(None).await);
        // Recording a send before its history row must not change how a prior
        // unaddressed reply (already queued ahead of that row) is routed.
        thread.record_send(ready(Ok(id(5)))).await.unwrap();
        assert!(!thread.should_echo(None).await);
        thread.observe_person(id(5)).await;
        thread.observe_person(id(4)).await; // Old chat row not yet recorded.
        assert!(thread.should_echo(None).await);
        assert!(!thread.should_echo(Some(id(3))).await);
        assert!(!thread.should_echo(Some(id(4))).await);
        drop((thread, reopened));

        let reopened = EchoBook::new(path);
        let thread = reopened.thread(&route);
        assert!(thread.should_echo(None).await);
        assert!(!thread.should_echo(Some(id(3))).await);
        for other in [
            Route {
                number: "301".into(),
                ..route.clone()
            },
            Route {
                agent: "other".into(),
                ..route.clone()
            },
            Route {
                address: "@other".into(),
                ..route.clone()
            },
        ] {
            let thread = reopened.thread(&other);
            assert!(thread.should_echo(Some(id(3))).await);
            assert!(thread.should_echo(None).await);
            thread.observe_person(id(6)).await;
            assert!(!thread.should_echo(Some(id(2))).await);
        }
    }

    #[tokio::test]
    async fn corrupt_record_defaults_to_fresh_and_is_replaced_on_next_save() {
        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let route = route();
        let path = book.path(&route);
        fs::write(&path, b"broken JSON").unwrap();
        let thread = book.thread(&route);
        assert!(
            thread.should_echo(None).await,
            "fresh unthreaded replies go to WhatsApp"
        );
        assert!(
            thread.should_echo(Some(id(1))).await,
            "unknown parent follows the fresh default too"
        );
        thread.record_send(ready(Ok(id(2)))).await.unwrap();
        drop(thread);
        let reopened = book.thread(&route);
        assert!(reopened.should_echo(Some(id(2))).await);
    }

    #[tokio::test]
    async fn legacy_ledger_preserves_last_chat_parent_after_new_whatsapp_message() {
        let dir = tempfile::tempdir().unwrap();
        let route = route();
        let book = EchoBook::new(dir.path().to_path_buf());
        fs::write(
            book.path(&route),
            br#"{"sent":[1],"last_person":{"id":2,"via_wa":false}}"#,
        )
        .unwrap();
        let thread = book.thread(&route);
        assert!(thread.should_echo(Some(id(1))).await);
        assert!(!thread.should_echo(None).await);
        thread.record_send(ready(Ok(id(3)))).await.unwrap();
        thread.observe_person(id(3)).await;
        drop(thread);

        let reloaded = book.thread(&route);
        assert!(!reloaded.should_echo(Some(id(2))).await);
        assert!(reloaded.should_echo(None).await);
    }

    #[tokio::test]
    async fn failed_save_keeps_the_successful_send_done_and_updates_in_memory_origin() {
        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let route = route();
        let path = book.path(&route);
        fs::create_dir(&path).unwrap(); // Unreadable as a file, cannot atomically replace.
        let thread = book.thread(&route);
        assert!(thread.should_echo(None).await);
        thread
            .record_send(ready(Ok(id(3))))
            .await
            .expect("ATM success must not be reported as a failed forward");
        assert!(path.is_dir());
        thread.observe_person(id(3)).await; // This write failure cannot stop outbound text either.
        assert!(thread.should_echo(Some(id(3))).await);
        assert!(thread.should_echo(None).await);
        fs::remove_dir(path).unwrap();
        thread.observe_person(id(4)).await; // The next successful write includes the existing ID.
        drop(thread);
        let reopened = book.thread(&route);
        assert!(reopened.should_echo(Some(id(3))).await);
        assert!(!reopened.should_echo(None).await);
    }

    #[tokio::test]
    async fn history_waits_for_the_send_id_without_serializing_inbound_sends() {
        let dir = tempfile::tempdir().unwrap();
        let thread = EchoBook::new(dir.path().to_path_buf()).thread(&route());
        let (started, in_flight) = oneshot::channel();
        let (finish, output) = oneshot::channel();
        let post = tokio::spawn({
            let thread = thread.clone();
            async move {
                thread
                    .record_send(async move {
                        started.send(()).unwrap();
                        Ok(output.await.unwrap())
                    })
                    .await
            }
        });
        in_flight.await.unwrap();
        // A second inbound send, e.g. text while a call sends, need not wait.
        thread.record_send(ready(Ok(id(2)))).await.unwrap();
        let observe = thread.observe_person(id(1));
        tokio::pin!(observe);
        tokio::select! {
            biased;
            result = &mut observe => panic!("classified without seeing atm send stdout: {result:?}"),
            () = tokio::task::yield_now() => (),
        }
        finish.send(id(1)).unwrap();
        post.await.unwrap().unwrap();
        observe.await;
        assert!(thread.should_echo(Some(id(1))).await);
        assert!(thread.should_echo(None).await);
    }

    #[tokio::test]
    async fn cancelled_send_releases_history_and_pruning_forgets_old_ids() {
        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let route = route();
        let thread = book.thread(&route);
        let (started, in_flight) = oneshot::channel();
        let post = tokio::spawn({
            let thread = thread.clone();
            async move {
                thread
                    .record_send(async move {
                        started.send(()).unwrap();
                        pending().await
                    })
                    .await
            }
        });
        in_flight.await.unwrap();
        post.abort();
        assert!(post.await.unwrap_err().is_cancelled());
        thread.observe_person(id(1)).await;
        assert!(!thread.should_echo(None).await);
        thread
            .ledger
            .lock()
            .unwrap()
            .sent
            .extend((2..=MAX_ORIGIN_IDS + 1).map(id));
        thread
            .record_send(ready(Ok(id(MAX_ORIGIN_IDS + 2))))
            .await
            .unwrap();
        let reloaded = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        assert_eq!(reloaded.ledger.lock().unwrap().sent.len(), MAX_ORIGIN_IDS);
        assert!(!reloaded.should_echo(Some(id(2))).await);
        assert!(reloaded.should_echo(Some(id(MAX_ORIGIN_IDS + 2))).await);
    }

    #[tokio::test]
    async fn forgotten_chat_parent_follows_latest_person_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let route = route();
        let thread = book.thread(&route);
        thread
            .ledger
            .lock()
            .unwrap()
            .chat
            .extend((1..=MAX_ORIGIN_IDS).map(id));
        thread.observe_person(id(MAX_ORIGIN_IDS + 1)).await;
        let wa = id(MAX_ORIGIN_IDS + 2);
        thread.record_send(ready(Ok(wa))).await.unwrap();
        thread.observe_person(wa).await;
        drop(thread);

        let reloaded = book.thread(&route);
        assert_eq!(reloaded.ledger.lock().unwrap().chat.len(), MAX_ORIGIN_IDS);
        assert!(reloaded.should_echo(Some(id(1))).await);
        assert!(!reloaded.should_echo(Some(id(2))).await);
    }
}

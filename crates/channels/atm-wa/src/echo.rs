//! Route-scoped origin tracking. ATM history IDs (not timestamps or bodies) identify WhatsApp sends.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{
    atm::{MessageId, Reply},
    attachment::outbound,
    call::Replies,
    config::Route,
    state::write_atomic,
};

// Bound the recorded WhatsApp send IDs per route.
const MAX_SENT_IDS: usize = 2048;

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
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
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
}

impl Ledger {
    fn load(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Self>(&bytes) {
                Ok(ledger) => return ledger,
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
    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, ledger: &Ledger, id: MessageId) {
        let result = serde_json::to_vec(ledger)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| write_atomic(&self.path, &bytes));
        if let Err(error) = result {
            eprintln!("atm-wa: could not save WhatsApp echo record for {id}: {error:#}");
        }
    }

    pub async fn record_send(
        &self,
        send: impl Future<Output = Result<MessageId>>,
    ) -> Result<MessageId> {
        self.sends_in_flight.send_modify(|count| *count += 1);
        let _active = SendInFlight(&self.sends_in_flight);
        let id = send.await?;
        let mut ledger = self.ledger();
        ledger.sent.insert(id);
        if ledger.sent.len() > MAX_SENT_IDS {
            ledger.sent.pop_first();
        }
        // ATM accepted the message. Keep the ID in memory and let ingress dedupe
        // the WhatsApp message even if the ledger couldn't be written to disk.
        self.save(&ledger, id);
        Ok(id)
    }

    pub async fn deliver(
        &self,
        calls: &Replies,
        route: &Route,
        reply: Reply,
        send_chat: impl AsyncFnOnce(outbound::Reply) -> Result<()>,
    ) -> Result<()> {
        let Reply {
            id,
            reply_to,
            also_answers,
            text,
        } = reply;
        let is_tag = |line: &str| line.trim() == "[whatsapp]";
        let tagged = text.lines().any(is_tag);
        let text = if tagged {
            text.split_inclusive('\n')
                .filter(|line| !is_tag(line))
                .collect()
        } else {
            text
        };
        let mut reply = outbound::Reply::split(text, id);
        // Tags and valid file/poll directives are never spoken.
        if !reply.text.trim().is_empty()
            && calls
                .try_speak(
                    route,
                    &reply.text,
                    reply_to.into_iter().chain(also_answers.iter().copied()),
                )
                .await
        {
            reply.text.clear();
        }
        if reply.text.trim().is_empty() && reply.items.is_empty() {
            return Ok(());
        }
        if !tagged && !self.should_echo(reply_to, &also_answers).await {
            eprintln!("atm-wa: skipping WhatsApp echo for {id}");
            return Ok(()); // Consumed, not a send failure to replay at restart.
        }
        send_chat(reply).await
    }

    #[cfg(test)]
    pub(super) fn has_sent(&self, id: MessageId) -> bool {
        self.ledger().sent.contains(&id)
    }

    async fn should_echo(&self, reply_to: Option<MessageId>, also_answers: &[MessageId]) -> bool {
        if reply_to.is_none() && also_answers.is_empty() {
            return false;
        }
        // ATM can publish a reply before `atm send` prints an answered id.
        // Wait for possible attribution without serializing inbound sends.
        let mut in_flight = self.sends_in_flight.subscribe();
        loop {
            let pending = *in_flight.borrow_and_update();
            let matched = {
                let ledger = self.ledger();
                reply_to
                    .iter()
                    .chain(also_answers)
                    .any(|id| ledger.sent.contains(id))
            };
            if matched {
                return true;
            }
            if pending == 0 || in_flight.changed().await.is_err() {
                return false;
            }
        }
    }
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
    async fn tag_is_a_trimmed_whole_line_and_only_nonempty_replies_send() {
        use crate::{attachment::outbound::Item, poll::Definition};

        let dir = tempfile::tempdir().unwrap();
        let route = route();
        let thread = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        thread.record_send(ready(Ok(id(1)))).await.unwrap();
        let calls = Replies::default();
        for (body, parent, expected) in [
            (
                "one\r\n  [whatsapp]\t\r\ntwo: [whatsapp]\r\n[whatsapp]",
                Some(id(2)),
                Some(("one\r\ntwo: [whatsapp]\r\n", vec![])),
            ),
            (
                "[whatsapp]\nsee attached\n[file] ~/report.pdf\n[poll] Pick one\n- A\n- B",
                None,
                Some((
                    "see attached\n",
                    vec![
                        Item::File("~/report.pdf".into()),
                        Item::Poll(
                            Definition::from_lines("Pick one", vec!["A".into(), "B".into()])
                                .unwrap(),
                        ),
                    ],
                )),
            ),
            (
                "[whatsapp]\n[file] ~/report.pdf",
                None,
                Some(("", vec![Item::File("~/report.pdf".into())])),
            ),
            (" \n[whatsapp]\n\t", None, None),
            ("[whatsapp]", Some(id(1)), None),
            ("[whatsapp] inline\n[WhatsApp]", None, None),
            ("no tag", Some(id(1)), Some(("no tag", vec![]))),
        ] {
            let mut sent = None;
            thread
                .deliver(
                    &calls,
                    &route,
                    Reply::new(id(3), parent, body),
                    async |reply| {
                        sent = Some((reply.text, reply.items));
                        Ok(())
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                sent,
                expected.map(|(text, items)| (text.into(), items)),
                "{body:?}"
            );
        }
    }

    #[tokio::test]
    async fn sent_ids_survive_restart_and_do_not_cross_route_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let route = route();
        let thread = EchoBook::new(path.clone()).thread(&route);
        assert!(!thread.should_echo(None, &[]).await);
        assert!(!thread.should_echo(Some(id(2)), &[]).await);
        thread.record_send(ready(Ok(id(2)))).await.unwrap();
        drop(thread);

        let reopened = EchoBook::new(path);
        let thread = reopened.thread(&route);
        assert!(thread.should_echo(Some(id(2)), &[]).await);
        assert!(!thread.should_echo(None, &[]).await);
        assert!(!thread.should_echo(Some(id(3)), &[]).await);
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
            assert!(!thread.should_echo(Some(id(2)), &[]).await);
            assert!(!thread.should_echo(Some(id(3)), &[id(2)]).await);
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
        assert!(!thread.should_echo(None, &[]).await);
        assert!(!thread.should_echo(Some(id(1)), &[]).await);
        thread.record_send(ready(Ok(id(2)))).await.unwrap();
        drop(thread);
        let reopened = book.thread(&route);
        assert!(reopened.should_echo(Some(id(2)), &[]).await);
    }

    #[tokio::test]
    async fn legacy_ledgers_keep_sent_ids_and_ignore_old_origin_fields() {
        let dir = tempfile::tempdir().unwrap();
        let route = route();
        let book = EchoBook::new(dir.path().to_path_buf());
        let path = book.path(&route);
        for legacy in [
            r#"{"sent":[1],"last_person":{"id":2,"via_wa":false}}"#,
            r#"{"sent":[1],"chat":[2],"last_person":{"id":1,"via_wa":true}}"#,
        ] {
            fs::write(&path, legacy).unwrap();
            let thread = book.thread(&route);
            assert!(thread.should_echo(Some(id(1)), &[]).await);
            assert!(!thread.should_echo(Some(id(2)), &[]).await);
            assert!(!thread.should_echo(None, &[]).await);
            thread.record_send(ready(Ok(id(3)))).await.unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"sent":[1,3]}"#);
        }
    }

    #[tokio::test]
    async fn failed_save_keeps_the_successful_send_done_and_updates_in_memory_origin() {
        let dir = tempfile::tempdir().unwrap();
        let book = EchoBook::new(dir.path().to_path_buf());
        let route = route();
        let path = book.path(&route);
        fs::create_dir(&path).unwrap(); // Unreadable as a file, cannot atomically replace.
        let thread = book.thread(&route);
        thread
            .record_send(ready(Ok(id(3))))
            .await
            .expect("ATM success must not be reported as a failed forward");
        assert!(path.is_dir());
        assert!(thread.should_echo(Some(id(3)), &[]).await);
        fs::remove_dir(path).unwrap();
        thread.record_send(ready(Ok(id(4)))).await.unwrap();
        drop(thread);
        let reopened = book.thread(&route);
        assert!(reopened.should_echo(Some(id(3)), &[]).await);
        assert!(reopened.should_echo(Some(id(4)), &[]).await);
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
        let also_answers = [id(1)];
        let echo = thread.should_echo(Some(id(3)), &also_answers);
        tokio::pin!(echo);
        tokio::select! {
            biased;
            result = &mut echo => panic!("classified without seeing atm send stdout: {result:?}"),
            () = tokio::task::yield_now() => (),
        }
        assert!(thread.should_echo(Some(id(2)), &[]).await);
        assert!(!thread.should_echo(None, &[]).await);
        finish.send(id(1)).unwrap();
        post.await.unwrap().unwrap();
        assert!(echo.await);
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
        assert!(!thread.should_echo(Some(id(1)), &[]).await);
        thread
            .ledger
            .lock()
            .unwrap()
            .sent
            .extend((2..=MAX_SENT_IDS + 1).map(id));
        thread
            .record_send(ready(Ok(id(MAX_SENT_IDS + 2))))
            .await
            .unwrap();
        let reloaded = EchoBook::new(dir.path().to_path_buf()).thread(&route);
        assert_eq!(reloaded.ledger.lock().unwrap().sent.len(), MAX_SENT_IDS);
        assert!(!reloaded.should_echo(Some(id(2)), &[]).await);
        assert!(reloaded.should_echo(Some(id(MAX_SENT_IDS + 2)), &[]).await);
    }
}

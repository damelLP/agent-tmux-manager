use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, Weak},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use whatsapp_rust::{
    Jid, PollVoteCiphertext, client::Client, wacore::poll::compute_option_hash,
    waproto::whatsapp::message::PollUpdateMessage,
};

use crate::{config::Route, state::write_atomic};

const MAX_POLLS: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Definition {
    pub question: String,
    pub options: Vec<String>,
}

impl Definition {
    pub fn from_lines(question: &str, options: Vec<String>) -> Option<Self> {
        let question = question.trim();
        let valid = |line: &str| !line.is_empty() && !line.chars().any(char::is_control);
        if !valid(question)
            || !(2..=12).contains(&options.len())
            || options
                .iter()
                .enumerate()
                .any(|(i, opt)| !valid(opt) || options.iter().take(i).any(|prior| prior == opt))
        {
            return None;
        }
        Some(Self {
            question: question.to_owned(),
            options,
        })
    }
}

pub struct Book {
    dir: PathBuf,
    threads: Mutex<BTreeMap<Route, Weak<Thread>>>,
}

impl Book {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            threads: Mutex::default(),
        }
    }

    pub fn thread(&self, route: &Route) -> Arc<Thread> {
        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(thread) = threads.get(route).and_then(Weak::upgrade) {
            return thread;
        }
        threads.retain(|_, thread| thread.strong_count() != 0);
        let path = self.dir.join(format!(
            "polls.{}.{}@{}.json",
            route.name(),
            route.number,
            route.agent
        ));
        let thread = Arc::new(Thread {
            polls: AsyncMutex::new(load(&path)),
            path,
        });
        threads.insert(route.clone(), Arc::downgrade(&thread));
        thread
    }
}

pub struct Thread {
    path: PathBuf,
    polls: AsyncMutex<VecDeque<StoredPoll>>,
}

fn load(path: &Path) -> VecDeque<StoredPoll> {
    match fs::read(path) {
        Ok(bytes) => {
            if let Ok(mut polls) = serde_json::from_slice::<VecDeque<StoredPoll>>(&bytes) {
                polls.drain(..polls.len().saturating_sub(MAX_POLLS));
                return polls;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return VecDeque::new(),
        Err(_) => (),
    }
    eprintln!("atm-wa: ignored unreadable WhatsApp poll ledger");
    VecDeque::new()
}

// Never log a record: it contains the original poll's encryption secret.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredPoll {
    id: String,
    definition: Definition,
    creator: String,
    secret: [u8; 32],
}

impl StoredPoll {
    pub async fn decrypt(
        &self,
        client: &Client,
        ciphertext: PollVoteCiphertext<'_>,
        voter: &Jid,
    ) -> Result<Vec<Vec<u8>>> {
        let creator: Jid = self
            .creator
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid stored poll creator"))?;
        Ok(client
            .polls()
            .decrypt_vote_raw(ciphertext, &self.secret, &self.id, &creator, voter)
            .await?)
    }

    fn render(&self, selected: &[Vec<u8>]) -> Result<String> {
        let option = match selected {
            [] => "(vote removed)",
            [hash] => self
                .definition
                .options
                .iter()
                .find(|option| compute_option_hash(option).as_slice() == hash)
                .map(String::as_str)
                .context("unknown poll option")?,
            _ => bail!("not a single-choice poll vote"),
        };
        Ok(format!(
            "[poll vote] {}: {option}",
            self.definition.question
        ))
    }

    #[cfg(test)]
    pub fn decrypt_test(
        &self,
        ciphertext: PollVoteCiphertext<'_>,
        voter: &Jid,
    ) -> Result<Vec<Vec<u8>>> {
        Ok(whatsapp_rust::wacore::poll::decrypt_poll_vote_with_secret(
            ciphertext,
            &self.secret,
            &self.id,
            &self.creator,
            &voter.to_string(),
        )?)
    }
}

impl Thread {
    pub async fn send(&self, client: &Client, to: &Jid, definition: Definition) -> Result<()> {
        self.record(async {
            let created = client
                .polls()
                .create(to, &definition.question, &definition.options, 1)
                .await
                .map_err(|_| anyhow::anyhow!("could not send WhatsApp poll"))?;
            Ok(StoredPoll {
                id: created.send_result().message_id.to_string(),
                definition,
                creator: created.creator().to_string(),
                secret: *created.secret().as_bytes(),
            })
        })
        .await
    }

    async fn record(&self, create: impl Future<Output = Result<StoredPoll>>) -> Result<()> {
        // An immediate vote can arrive before the SDK send completes. Wait for
        // attribution on this route, but never serialize sends across routes.
        let mut polls = self.polls.lock().await;
        polls.push_back(create.await?);
        if polls.len() > MAX_POLLS {
            polls.pop_front();
        }
        let bytes = serde_json::to_vec(&*polls).context("encode WhatsApp poll ledger")?;
        write_atomic(&self.path, &bytes).context("save WhatsApp poll ledger")
    }

    pub async fn notice(
        &self,
        update: &PollUpdateMessage,
        voter: &Jid,
        decrypt: &impl AsyncFn(&StoredPoll, PollVoteCiphertext<'_>, &Jid) -> Result<Vec<Vec<u8>>>,
    ) -> Result<String> {
        let id = update
            .poll_creation_message_key
            .id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("missing poll ID")?;
        let ciphertext = PollVoteCiphertext {
            enc_payload: update
                .vote
                .enc_payload
                .as_deref()
                .context("missing poll vote payload")?,
            enc_iv: update
                .vote
                .enc_iv
                .as_deref()
                .context("missing poll vote IV")?,
        };
        let original = self
            .polls
            .lock()
            .await
            .iter()
            .find(|entry| entry.id == id)
            .cloned()
            .context("unknown poll")?;
        let selected = decrypt(&original, ciphertext, voter)
            .await
            .context("could not decrypt poll vote")?;
        original.render(&selected)
    }

    #[cfg(test)]
    pub async fn record_test(&self, id: &str, creator: &Jid, secret: [u8; 32]) -> Result<()> {
        self.record(std::future::ready(Ok(StoredPoll {
            id: id.into(),
            definition: Definition::from_lines("Question?", vec!["Yes".into(), "No".into()])
                .unwrap(),
            creator: creator.to_string(),
            secret,
        })))
        .await
    }
}

#[cfg(test)]
pub fn test_vote(
    id: &str,
    creator: &Jid,
    voter: &Jid,
    secret: &[u8; 32],
    options: &[&str],
) -> PollUpdateMessage {
    use whatsapp_rust::{
        wacore::poll::encrypt_poll_vote_with_secret,
        waproto::whatsapp::{MessageKey, message::PollEncValue},
    };
    let hashes: Vec<_> = options
        .iter()
        .map(|option| compute_option_hash(option).to_vec())
        .collect();
    let (payload, iv) = encrypt_poll_vote_with_secret(
        &hashes,
        secret,
        id,
        &creator.to_string(),
        &voter.to_string(),
    )
    .unwrap();
    let mut vote = PollUpdateMessage::default();
    let mut key = MessageKey::default();
    key.id = Some(id.into());
    vote.poll_creation_message_key = key.into();
    let mut encrypted = PollEncValue::default();
    encrypted.enc_payload = Some(payload);
    encrypted.enc_iv = Some(iv.to_vec());
    vote.vote = encrypted.into();
    vote
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn route() -> Route {
        Route {
            address: "@owner".into(),
            number: "200".into(),
            agent: "helper".into(),
            guest: false,
        }
    }

    #[tokio::test]
    async fn ledger_is_private_and_pruned_by_creation_order_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let book = Book::new(dir.path());
        let route = route();
        let creator = Jid::pn("100");
        let thread = book.thread(&route);
        thread
            .record_test("z-first", &creator, [3; 32])
            .await
            .unwrap();
        {
            let mut polls = thread.polls.lock().await;
            let first = polls.front().unwrap().clone();
            for i in 1..MAX_POLLS {
                polls.push_back(StoredPoll {
                    id: format!("m{i}"),
                    ..first.clone()
                });
            }
        }
        thread
            .record_test("a-newest", &creator, [4; 32])
            .await
            .unwrap();
        assert_eq!(
            fs::metadata(&thread.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop((thread, book));

        let book = Book::new(dir.path());
        let thread = book.thread(&route);
        let reopened = thread.polls.lock().await;
        assert_eq!(reopened.len(), MAX_POLLS);
        assert_eq!(reopened.front().unwrap().id, "m1");
        assert_eq!(reopened.back().unwrap().id, "a-newest");
        assert_eq!(reopened.back().unwrap().secret, [4; 32]);
        assert!(
            book.thread(&Route {
                agent: "other".into(),
                ..route
            })
            .polls
            .lock()
            .await
            .is_empty()
        );
    }

    #[tokio::test]
    async fn vote_arriving_during_create_waits_for_persistence_on_its_route() {
        let dir = tempfile::tempdir().unwrap();
        let thread = Book::new(dir.path()).thread(&route());
        let creator = Jid::pn("100");
        let voter = Jid::pn("200");
        let secret = [5; 32];
        let update = test_vote("first", &creator, &voter, &secret, &["Yes"]);
        let (started, in_flight) = tokio::sync::oneshot::channel();
        let (finish, created) = tokio::sync::oneshot::channel();
        let create = thread.record(async {
            started.send(()).unwrap();
            created.await.unwrap();
            Ok(StoredPoll {
                id: "first".into(),
                definition: Definition::from_lines("Question?", vec!["Yes".into(), "No".into()])
                    .unwrap(),
                creator: creator.to_string(),
                secret,
            })
        });
        let vote = async {
            in_flight.await.unwrap();
            let decrypt =
                async |original: &StoredPoll, ciphertext: PollVoteCiphertext<'_>, voter: &Jid| {
                    original.decrypt_test(ciphertext, voter)
                };
            let notice = thread.notice(&update, &voter, &decrypt);
            tokio::pin!(notice);
            tokio::select! {
                biased;
                _ = &mut notice => panic!("vote classified before create completed"),
                () = tokio::task::yield_now() => (),
            }
            finish.send(()).unwrap();
            assert_eq!(notice.await.unwrap(), "[poll vote] Question?: Yes");
        };
        let (result, _) = tokio::join!(create, vote);
        result.unwrap();
    }
}

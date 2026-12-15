//! The message store: one append-only file, `<root>/messages/log.jsonl`.

use crate::attachments::{self, Staged};
use crate::images::{self, Imported};
use crate::incident::{Incident, Kind};
use crate::pulse::Pulse;
use atm_core::address::{Address, AddressKind};
use atm_core::id::{MessageId, StoreId, ValidId};
use atm_core::limits::{MAX_BODY, MAX_LINE};
use atm_core::message::{Draft, Message, Origin};
use atm_core::paths::Paths;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroU64;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Store {
    state: Mutex<State>,
    images: PathBuf,
    /// Moved on by every message stored.
    changed: Arc<Pulse>,
}

struct State {
    log: File,
    // None if a failed append could not be cut back safely.
    good_len: Option<u64>,
    messages: Vec<Message>,
    /// Replacement IDs, in log order. Recovery can replay edits without cloning the whole log.
    edits: Vec<MessageId>,
    origins: Origins,
    incidents: HashSet<Incident>,
    /// Fingerprint of the first complete log line; an empty store has no identity.
    identity: Option<StoreId>,
}

#[derive(Default)]
struct AppendDetails<'a> {
    files: Option<&'a Staged>,
    edits: Option<MessageId>,
    also_answers: Vec<MessageId>,
    origin: Option<Origin>,
    via_channel: Option<ValidId>,
    incident: Option<Incident>,
}

/// A notice and its incident are committed by the same append. The extra field is local
/// to disk: ordinary history replies and peer deliveries still serialize only `Message`.
#[derive(Serialize, Deserialize)]
struct LogLine<M> {
    #[serde(flatten)]
    message: M,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incident: Option<Incident>,
}

#[derive(Default)]
struct Origins {
    ids: HashMap<Origin, MessageId>,
    high: HashMap<ValidId, HashMap<StoreId, NonZeroU64>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OriginStatus {
    New,
    Had,
    OtherContent,
    BelowMark,
}

pub(crate) enum PeerAppend {
    Stored(Box<Message>),
    Had,
    OtherContent,
    BelowMark,
}

impl State {
    fn origin_status(&self, origin: &Origin, draft: &Draft) -> OriginStatus {
        if let Some(id) = self.origins.ids.get(origin) {
            // Check only what crosses unchanged. Arrival can clamp sent_at, and a reply link
            // may not resolve the same way on a retry.
            let same = index(*id)
                .and_then(|i| self.messages.get(i))
                .is_some_and(|m| {
                    m.from == draft.from
                        && m.to == draft.to
                        && m.body == draft.body
                        && m.blocker == draft.blocker
                        && m.fyi == draft.fyi
                        && m.notice == draft.notice
                        && m.final_text == draft.final_text
                });
            if same {
                OriginStatus::Had
            } else {
                OriginStatus::OtherContent
            }
        } else if self
            .origins
            .high
            .get(origin.peer())
            .and_then(|stores| stores.get(origin.store()))
            .is_some_and(|high| origin.number() <= *high)
        {
            OriginStatus::BelowMark
        } else {
            OriginStatus::New
        }
    }
}

impl Origins {
    fn record(&mut self, message: &Message) {
        if let Some(origin) = &message.origin {
            self.ids.entry(origin.clone()).or_insert(message.id);
            let high = self
                .high
                .entry(origin.peer().clone())
                .or_default()
                .entry(origin.store().clone())
                .or_insert(origin.number());
            *high = (*high).max(origin.number());
        }
    }
}

/// The most messages [`Store::read_after`] looks at under the lock, however far behind its reader is.
const SCAN: usize = 1024;

impl Store {
    /// Opens the message log under the state root, trimming any torn final line.
    pub fn open(dir: &Path) -> io::Result<Store> {
        let paths = Paths::at(dir);
        let folder = paths.messages();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)?;
        fs::set_permissions(&folder, Permissions::from_mode(0o700))?;
        let images = paths.message_images();
        match DirBuilder::new().mode(0o700).create(&images) {
            Ok(()) => File::open(&folder)?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&images)?.is_dir() {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
        let path = paths.log();
        let log = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        log.set_permissions(Permissions::from_mode(0o600))?;
        let Loaded {
            messages,
            good_len,
            origins,
            incidents,
            identity,
        } = load(&log, &path)?;
        let edits = messages
            .iter()
            .filter(|m| m.edits.is_some())
            .map(|m| m.id)
            .collect();
        if good_len < log.metadata()?.len() {
            log.set_len(good_len)?;
            log.sync_data()?;
        }
        Ok(Store {
            state: Mutex::new(State {
                log,
                good_len: Some(good_len),
                messages,
                edits,
                origins,
                incidents,
                identity,
            }),
            images,
            changed: Arc::default(),
        })
    }

    pub(crate) fn identity(&self) -> Option<StoreId> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .identity
            .clone()
    }

    /// Moved on by every message stored.
    pub fn changed(&self) -> Arc<Pulse> {
        Arc::clone(&self.changed)
    }

    pub fn append(&self, draft: Draft) -> io::Result<Message> {
        self.append_attachments(draft, &[], None, None)
    }

    pub(crate) fn append_attachments(
        &self,
        draft: Draft,
        images: &[Imported],
        files: Option<&Staged>,
        via_channel: Option<ValidId>,
    ) -> io::Result<Message> {
        let message = self.append_locked(
            &mut self.state.lock().unwrap_or_else(PoisonError::into_inner),
            draft,
            images,
            AppendDetails {
                files,
                via_channel,
                ..AppendDetails::default()
            },
        )?;
        self.changed.bump();
        Ok(message)
    }

    /// Lets the door answer a retry before consulting today's reach or running agents.
    pub(crate) fn origin_status(&self, origin: &Origin, draft: &Draft) -> OriginStatus {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .origin_status(origin, draft)
    }

    pub(crate) fn by_origin(&self, origin: &Origin) -> Option<Message> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let id = state.origins.ids.get(origin)?;
        state.messages.get(index(*id)?).cloned()
    }

    /// One durable append per peer origin, including when two calls race.
    pub(crate) fn append_peer(&self, draft: Draft, origin: Origin) -> io::Result<PeerAppend> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match state.origin_status(&origin, &draft) {
            OriginStatus::Had => return Ok(PeerAppend::Had),
            OriginStatus::OtherContent => return Ok(PeerAppend::OtherContent),
            OriginStatus::BelowMark => return Ok(PeerAppend::BelowMark),
            OriginStatus::New => (),
        }
        if !matches!(&draft.from, Address::Remote(remote) if remote.peer() == origin.peer().as_str())
        {
            return Err(io::Error::other("peer message and origin disagree"));
        }
        let message = self.append_locked(
            &mut state,
            draft,
            &[],
            AppendDetails {
                origin: Some(origin),
                ..AppendDetails::default()
            },
        )?;
        state.origins.record(&message);
        drop(state);
        self.changed.bump();
        Ok(PeerAppend::Stored(Box::new(message)))
    }

    /// Commits an edit in one log line. Only after the append succeeds is the old message marked
    /// withdrawn in history. Loading the log derives the same mark from the replacement's `edits`.
    pub(crate) fn append_edit(
        &self,
        id: MessageId,
        body: String,
        sent_at: Option<u64>,
    ) -> io::Result<Message> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let index = index(id).ok_or_else(|| io::Error::other("message id out of range"))?;
        let old = state
            .messages
            .get(index)
            .filter(|m| !m.withdrawn)
            .ok_or_else(|| io::Error::other("edit target is missing or withdrawn"))?;
        let draft = Draft {
            from: old.from.clone(),
            to: old.to.clone(),
            body,
            reply_to: old.reply_to,
            blocker: old.blocker,
            fyi: old.fyi,
            notice: false,
            final_text: false,
            firing: None,
            sent_at,
        };
        let message = self.append_locked(
            &mut state,
            draft,
            &[],
            AppendDetails {
                edits: Some(id),
                ..AppendDetails::default()
            },
        )?;
        if let Some(old) = state.messages.get_mut(index) {
            old.withdrawn = true;
        }
        state.edits.push(message.id);
        drop(state);
        self.changed.bump();
        Ok(message)
    }

    /// The edits after a worker's checkpoint, for its recipient only and in log order.
    pub(crate) fn edits_after(&self, mark: u64, to: &Address) -> Vec<(MessageId, MessageId)> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let start = state.edits.partition_point(|id| id.number() <= mark);
        state
            .edits
            .iter()
            .skip(start)
            .filter_map(|id| {
                let message = state.messages.get(index(*id)?)?;
                if &message.to == to {
                    message.edits.map(|old| (old, *id))
                } else {
                    None
                }
            })
            .collect()
    }

    /// A waiting `send` stays registered under the original ID, even when its text was edited.
    pub(crate) fn original(&self, id: MessageId) -> MessageId {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        original(&state.messages, id)
    }

    /// One timestamp per person-authored original with a second answer, in append order.
    /// A thread link alone isn't an answer: the addresses must be the original pair, reversed.
    pub(crate) fn second_answer_times(&self) -> Vec<u64> {
        use std::collections::hash_map::Entry;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let messages = &state.messages;
        let mut first = HashMap::new();
        let mut second = Vec::new();
        for answer in messages
            .iter()
            .filter(|m| !m.withdrawn && m.to.kind() == AddressKind::Person)
        {
            for linked in answer.answer_ids() {
                let id = original(messages, *linked);
                let Some(asked) = message_for(messages, id) else {
                    continue;
                };
                if *linked >= answer.id
                    || asked.from != answer.to
                    || asked.to != answer.from
                    || asked.firing.is_some()
                    || asked.notice
                    || asked.final_text
                {
                    continue;
                }
                match first.entry(id) {
                    Entry::Vacant(entry) => {
                        entry.insert(Some(answer.id));
                    }
                    // Multiple links to the same original in this record still make only one answer.
                    Entry::Occupied(mut entry) if entry.get().is_some_and(|id| id != answer.id) => {
                        entry.insert(None);
                        second.push(answer.at);
                    }
                    _ => {}
                }
            }
        }
        second
    }

    pub(crate) fn held_delivery_times(&self) -> Vec<u64> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .incidents
            .iter()
            .filter(|event| event.kind == Kind::HeldDelivery)
            .map(|event| event.at)
            .collect()
    }

    /// Appends an answer atmd writes itself (a final text or a notice) once per original message and sender,
    /// under the store's one lock. An explicit reply does not replace final text to a person.
    pub fn append_unless_answered(&self, draft: Draft) -> io::Result<Option<Message>> {
        self.append_answer(draft, Vec::new())
    }

    /// A grouped answer records the anchor and any other unanswered IDs in the same durable append.
    pub(crate) fn append_answer(
        &self,
        draft: Draft,
        mut also_answers: Vec<MessageId>,
    ) -> io::Result<Option<Message>> {
        let id = draft.reply_to.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "an answer must name its original message",
            )
        })?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let include_explicit = !(draft.final_text && draft.to.kind() == AddressKind::Person);
        if answered_by(&state.messages, &draft.from, include_explicit, |asked| {
            asked == id
        }) {
            return Ok(None);
        }
        if !also_answers.is_empty() {
            // A direct reply to an addition settles just that addition, not the anchor or the other IDs.
            let mut pending: HashSet<_> = also_answers.iter().copied().collect();
            for answer in state
                .messages
                .iter()
                .filter(|m| !m.withdrawn && m.from == draft.from)
            {
                for id in answer.answer_ids() {
                    pending.remove(id);
                }
            }
            also_answers.retain(|id| pending.contains(id));
        }
        let message = self.append_locked(
            &mut state,
            draft,
            &[],
            AppendDetails {
                also_answers,
                ..AppendDetails::default()
            },
        )?;
        drop(state);
        self.changed.bump();
        Ok(Some(message))
    }

    pub(crate) fn append_incident_notice(
        &self,
        draft: Draft,
        incident: Incident,
    ) -> io::Result<Option<Message>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.incidents.contains(&incident) {
            return Ok(None);
        }
        let message = self.append_locked(
            &mut state,
            draft,
            &[],
            AppendDetails {
                incident: Some(incident),
                ..AppendDetails::default()
            },
        )?;
        drop(state);
        self.changed.bump();
        Ok(Some(message))
    }

    fn append_locked(
        &self,
        state: &mut State,
        draft: Draft,
        images: &[Imported],
        details: AppendDetails<'_>,
    ) -> io::Result<Message> {
        let good_len = state.good_len.ok_or_else(|| {
            io::Error::other("message log needs to be reopened after a failed append")
        })?;
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        let at = u64::try_from(at.as_millis()).map_err(io::Error::other)?;
        let id = MessageId::new(state.messages.len() as u64 + 1)
            .ok_or_else(|| io::Error::other("message id exhausted"))?;
        let mut body = draft.body;
        let files = details
            .files
            .map_or(&[][..], |staged| staged.files.as_slice());
        if !files.is_empty() {
            body.push_str(&attachments::lines(
                Path::new(atm_sandbox::BOX_IMAGES),
                id,
                files,
            ));
            if body.len() > MAX_BODY {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "message with attachment lines is too long",
                ));
            }
        }
        let message = Message {
            id,
            from: draft.from,
            to: draft.to,
            body,
            images: images.iter().map(|image| image.info.clone()).collect(),
            files: files.to_vec(),
            reply_to: draft.reply_to,
            also_answers: details.also_answers,
            edits: details.edits,
            withdrawn: false,
            blocker: draft.blocker,
            fyi: draft.fyi,
            notice: draft.notice,
            final_text: draft.final_text,
            firing: draft.firing,
            at,
            sent_at: draft.sent_at.map(|sent_at| sent_at.min(at)),
            origin: details.origin,
            via_channel: details.via_channel,
        };
        let entry = LogLine {
            message: &message,
            incident: details.incident,
        };
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        // Keep the encoded metadata within one history reply, with room for its envelope.
        if details.files.is_some() && line.len() > MAX_LINE - 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoded message with attachments is too long",
            ));
        }
        let identity = state
            .messages
            .is_empty()
            .then(|| fingerprint(&line))
            .transpose()?;
        // Make the files durable before their metadata reaches history or the worker. A crash before
        // the append may leave unreferenced files; the next append with this id can replace them.
        if let Err(error) = images::save(&self.images, message.id, images) {
            images::discard(&self.images, message.id, images);
            return Err(error);
        }
        if let Some(staged) = details.files {
            if let Err(error) = staged.publish(&self.images, id) {
                images::discard(&self.images, id, images);
                return Err(error);
            }
        }
        if let Err(error) = state
            .log
            .write_all(&line)
            .and_then(|()| state.log.sync_data())
        {
            if state
                .log
                .set_len(good_len)
                .and_then(|()| state.log.sync_data())
                .is_err()
            {
                state.good_len = None;
            } else {
                images::discard(&self.images, id, images);
                if details.files.is_some() {
                    attachments::discard(&self.images, id);
                }
            }
            return Err(error);
        }
        state.good_len = Some(good_len + line.len() as u64);
        if let Some(identity) = identity {
            state.identity = Some(identity);
        }
        if let Some(incident) = entry.incident {
            state.incidents.insert(incident);
        }
        state.messages.push(message.clone());
        Ok(message)
    }

    pub fn get(&self, id: &MessageId) -> Option<Message> {
        let index = index(*id)?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.messages.get(index).cloned()
    }

    /// The firing's message id, or the install that sent the starter, without copying its body.
    pub(crate) fn starter_context(
        &self,
        id: &MessageId,
    ) -> Option<(Option<MessageId>, Option<ValidId>)> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        index(*id)
            .and_then(|index| state.messages.get(index))
            .map(|m| {
                (
                    m.firing.is_some().then_some(m.id),
                    m.received_peer().cloned(),
                )
            })
    }

    /// Whether this still-pending message can start a turn, without copying its body.
    pub(crate) fn can_wake(&self, id: &MessageId) -> bool {
        let Some(index) = index(*id) else {
            return false;
        };
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .messages
            .get(index)
            .is_some_and(|m| !m.fyi && !m.withdrawn)
    }

    /// A non-FYI wake still in delivery. Internal notices aren't themselves incidents:
    /// a notice held at its recipient must not make a chain of further notices.
    pub(crate) fn held_candidate(&self, id: MessageId) -> Option<bool> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let m = state.messages.get(index(id)?)?;
        (!m.fyi && !m.withdrawn && !m.notice).then_some(m.firing.is_some())
    }

    /// A message from `who` answers or follows up `id`.
    pub fn answered_by(&self, id: &MessageId, who: &Address) -> bool {
        answered_by(
            &self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .messages,
            who,
            true,
            |asked| asked == id,
        )
    }

    /// Messages numbered above `number`, oldest first.
    pub fn after(&self, number: u64) -> Vec<Message> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let start = state.messages.partition_point(|m| m.number() <= number);
        state.messages.iter().skip(start).cloned().collect()
    }

    /// Shows `visit` every message, oldest first, without copying them.
    pub fn each(&self, visit: &mut dyn FnMut(&Message)) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.messages.iter().for_each(visit);
    }

    /// The latest `last` messages `keep` picks, oldest first, and the number of the newest message of all at that
    /// moment: a follower reads on from there with [`Store::read_after`]. Only those are copied, and the store is
    /// looked through from its end [`SCAN`] messages at a time, each under the lock alone: messages are only ever
    /// added, so what was before the moment stays where it was, and a sender waits on no more than one batch.
    pub fn select(&self, keep: &dyn Fn(&Message) -> bool, last: usize) -> (Vec<Message>, u64) {
        let (mut end, newest) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                state.messages.len(),
                state.messages.last().map_or(0, Message::number),
            )
        };
        let mut kept = Vec::new();
        while end > 0 && kept.len() < last {
            let start = end.saturating_sub(SCAN);
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let batch = state.messages.get(start..end).unwrap_or_default();
            for message in batch.iter().rev().filter(|m| keep(m)) {
                if kept.len() == last {
                    break;
                }
                kept.push(message.clone());
            }
            end = start;
        }
        kept.reverse();
        (kept, newest)
    }

    /// For a follower: the messages after `cursor` that `keep` picks, oldest first, at most `max`, and the cursor to
    /// read on from. It looks at no more than [`SCAN`] messages, so a reader far behind holds the lock briefly and
    /// costs a sender nothing; it catches up a call at a time.
    pub fn read_after(
        &self,
        cursor: u64,
        keep: &dyn Fn(&Message) -> bool,
        max: usize,
    ) -> (Vec<Message>, u64) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let start = state.messages.partition_point(|m| m.number() <= cursor);
        let mut kept = Vec::new();
        let mut next = cursor;
        for message in state.messages.iter().skip(start).take(SCAN) {
            if kept.len() == max {
                break;
            }
            next = message.number();
            if keep(message) {
                kept.push(message.clone());
            }
        }
        (kept, next)
    }

    /// A queue count at one log cut, without copying bodies or holding the store lock across all of it.
    pub(crate) fn count_after(&self, number: u64, keep: &dyn Fn(&Message) -> bool) -> usize {
        let mut index = usize::try_from(number).unwrap_or(usize::MAX);
        let end = usize::try_from(self.last_number()).unwrap_or(usize::MAX);
        let mut count = 0;
        while index < end {
            let next = index.saturating_add(SCAN).min(end);
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let batch = state.messages.get(index..next).unwrap_or_default();
            count += batch.iter().filter(|m| keep(m)).count();
            index = next;
        }
        count
    }

    /// 0 when empty.
    pub fn last_number(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .messages
            .len() as u64
    }
}

fn index(id: MessageId) -> Option<usize> {
    usize::try_from(id.number() - 1).ok()
}

fn message_for(messages: &[Message], id: MessageId) -> Option<&Message> {
    messages.get(index(id)?)
}

fn original(messages: &[Message], mut id: MessageId) -> MessageId {
    while let Some(old) = message_for(messages, id).and_then(|m| m.edits) {
        id = old;
    }
    id
}

fn answered_by(
    messages: &[Message],
    who: &Address,
    include_explicit: bool,
    matches: impl Fn(&MessageId) -> bool,
) -> bool {
    messages.iter().any(|m| {
        !m.withdrawn
            && &m.from == who
            && (include_explicit || m.notice || m.final_text)
            && m.answer_ids().any(&matches)
    })
}

/// Hash the bytes as stored, including the newline. Re-serializing an older log line could change its id.
fn fingerprint(line: &[u8]) -> io::Result<StoreId> {
    const LABEL: &[u8] = b"atm-federation-store-v1\0";
    let digest = Sha256::new()
        .chain_update(LABEL)
        .chain_update(line)
        .finalize();
    let text: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    StoreId::try_from(text).map_err(io::Error::other)
}

struct Loaded {
    messages: Vec<Message>,
    good_len: u64,
    origins: Origins,
    incidents: HashSet<Incident>,
    identity: Option<StoreId>,
}

fn load(log: &File, path: &Path) -> io::Result<Loaded> {
    let len = log.metadata()?.len();
    let mut reader = BufReader::new(log);
    let mut messages: Vec<Message> = Vec::new();
    let mut origins = Origins::default();
    let mut incidents = HashSet::new();
    let mut identity = None;
    let mut good_len = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            break; // EOF, or a line whose newline was never written.
        }
        let end = good_len + read as u64;
        let number = messages.len() + 1;
        let bad_line = |why: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: line {number}: {why}", path.display()),
            )
        };
        let LogLine { message, incident } = match serde_json::from_slice::<LogLine<Message>>(&line)
        {
            Ok(entry) => entry,
            // A torn final JSON value may be trimmed. A complete value with a bad id is corruption.
            Err(error) if end == len && (error.is_syntax() || error.is_eof()) => break,
            Err(error) => return Err(bad_line(&error.to_string())),
        };
        if message.number() != number as u64 {
            return Err(bad_line(&format!(
                "expected id m{number}, got {}",
                message.id
            )));
        }
        if let Some(id) = message.edits {
            let original = index(id)
                .and_then(|i| messages.get_mut(i))
                .filter(|old| {
                    !old.withdrawn
                        && old.from == message.from
                        && old.to == message.to
                        && old.reply_to == message.reply_to
                        && old.blocker == message.blocker
                })
                .ok_or_else(|| bad_line(&format!("invalid edit of {id}")))?;
            original.withdrawn = true;
        }
        if number == 1 {
            identity = Some(fingerprint(&line)?);
        }
        origins.record(&message);
        if let Some(incident) = incident {
            incidents.insert(incident);
        }
        messages.push(message);
        good_len = end;
    }
    Ok(Loaded {
        messages,
        good_len,
        origins,
        incidents,
        identity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft() -> Draft {
        Draft {
            firing: None,
            from: Address::Person("ada".into()),
            to: Address::Agent("reviewer".into()),
            body: "first line\nsecond line".into(),
            reply_to: None,
            blocker: true,
            fyi: false,
            notice: false,
            final_text: false,
            sent_at: None,
        }
    }

    fn add_bytes(path: &Path, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    #[test]
    fn double_answers_count_once_per_person_original_including_grouped_and_edited_links() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let original = store.append(draft()).unwrap();
        let revised = store
            .append_edit(original.id, "edited".into(), None)
            .unwrap();
        let anchor = store.append(draft()).unwrap();
        let answering = |about| Draft {
            from: original.to.clone(),
            to: original.from.clone(),
            reply_to: Some(about),
            ..draft()
        };

        // Two links to a single original in a grouped answer are not two answers.
        store
            .append_answer(answering(anchor.id), vec![original.id, revised.id])
            .unwrap();
        assert!(store.second_answer_times().is_empty());
        store
            .append(Draft {
                from: Address::Agent("bystander".into()),
                ..answering(revised.id)
            })
            .unwrap();
        store
            .append(Draft {
                to: Address::Person("different".into()),
                ..answering(original.id)
            })
            .unwrap();
        assert!(store.second_answer_times().is_empty());

        let second = store.append(answering(revised.id)).unwrap();
        assert_eq!(store.second_answer_times(), [second.at]);
        store.append(answering(original.id)).unwrap();
        assert_eq!(store.second_answer_times(), [second.at]);
        drop(store);
        assert_eq!(
            Store::open(tmp.path()).unwrap().second_answer_times(),
            [second.at]
        );
    }

    #[test]
    fn the_first_complete_log_line_identifies_the_store() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.identity(), None);
        store.append(draft()).unwrap();
        let id = store.identity().unwrap();
        store.append(draft()).unwrap();
        assert_eq!(store.identity().as_ref(), Some(&id));
        drop(store);
        assert_eq!(
            Store::open(tmp.path()).unwrap().identity().as_ref(),
            Some(&id)
        );
        fs::write(paths.log(), b"{torn").unwrap();
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.identity(), None);
        assert_eq!(
            store
                .append(Draft {
                    body: "new first line".into(),
                    ..draft()
                })
                .unwrap()
                .number(),
            1
        );
        assert_ne!(store.identity().as_ref(), Some(&id));
        assert!(!paths.messages().join("store-id").exists());
    }

    #[test]
    fn concurrent_peer_appends_store_once_and_recovery_keeps_the_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let origin = |number| {
            serde_json::from_value::<Origin>(serde_json::json!({
                "peer": "south", "store": "0123456789abcdef0123456789abcdef", "number": number,
            }))
            .unwrap()
        };
        let draft = || Draft {
            from: serde_json::from_str(r#""coder@south""#).unwrap(),
            ..draft()
        };
        let gate = std::sync::Barrier::new(2);
        let (one, two) = std::thread::scope(|scope| {
            let append = || {
                gate.wait();
                store.append_peer(draft(), origin(4)).unwrap()
            };
            let one = scope.spawn(append);
            let two = append();
            (one.join().unwrap(), two)
        });
        let saved = match (one, two) {
            (PeerAppend::Stored(saved), PeerAppend::Had)
            | (PeerAppend::Had, PeerAppend::Stored(saved)) => saved,
            _ => panic!("one call must append and the other must return had"),
        };
        assert_eq!(store.last_number(), 1);
        drop(store);
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.by_origin(&origin(4)).as_ref(), Some(saved.as_ref()));
        assert!(matches!(
            store.append_peer(draft(), origin(4)).unwrap(),
            PeerAppend::Had
        ));
        let changed = Draft {
            body: "different".into(),
            ..draft()
        };
        assert!(matches!(
            store.append_peer(changed, origin(4)).unwrap(),
            PeerAppend::OtherContent
        ));
        assert!(matches!(
            store.append_peer(draft(), origin(3)).unwrap(),
            PeerAppend::BelowMark
        ));
        assert_eq!(store.last_number(), 1);
    }

    #[test]
    fn append_assigns_ids_and_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        let store = Store::open(tmp.path()).unwrap();
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let saved = ["m1", "m2", "m3"].map(|id| {
            let message = store.append(draft()).unwrap();
            assert_eq!(message.id.to_string(), id);
            assert_eq!(message.from, Address::Person("ada".into()));
            assert_eq!(message.to, Address::Agent("reviewer".into()));
            assert_eq!(message.body, "first line\nsecond line");
            assert!(message.blocker);
            assert!(u128::from(message.at) >= before.as_millis());
            message
        });
        assert_eq!(
            fs::read(paths.log())
                .unwrap()
                .split_inclusive(|b| *b == b'\n')
                .count(),
            3
        );
        drop(store);
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.after(0), saved);
        assert_eq!(store.append(draft()).unwrap().id.to_string(), "m4");
    }

    #[test]
    fn concurrent_replies_from_one_address_are_appended_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let original = store.append(draft()).unwrap();
        let ready = std::sync::Barrier::new(8);
        let replies = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|n| {
                    let (store, ready, original) = (&store, &ready, &original);
                    scope.spawn(move || {
                        ready.wait();
                        store
                            .append_unless_answered(Draft {
                                from: original.to.clone(),
                                to: original.from.clone(),
                                reply_to: Some(original.id),
                                body: format!("reply {n}"),
                                ..draft()
                            })
                            .unwrap()
                    })
                })
                .collect();
            workers
                .into_iter()
                .filter_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id.to_string(), "m2");
        let unrelated = store
            .append_unless_answered(Draft {
                from: Address::Agent("other".into()),
                to: original.from,
                reply_to: Some(original.id),
                ..draft()
            })
            .unwrap()
            .unwrap();
        drop(store);
        let reopened = Store::open(tmp.path()).unwrap();
        assert_eq!(reopened.after(1), [replies[0].clone(), unrelated]);
    }

    #[test]
    fn final_text_after_an_explicit_reply_is_still_appended_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let original = store.append(draft()).unwrap();
        let reply = Draft {
            from: original.to,
            to: original.from,
            reply_to: Some(original.id),
            blocker: false,
            body: "progress".into(),
            ..draft()
        };
        store.append(reply.clone()).unwrap();
        let final_reply = Draft {
            final_text: true,
            body: "done".into(),
            ..reply
        };
        assert!(store
            .append_unless_answered(final_reply.clone())
            .unwrap()
            .is_some());
        assert!(store.append_unless_answered(final_reply).unwrap().is_none());
        assert_eq!(store.last_number(), 3);
    }

    #[test]
    fn store_files_are_private() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::at(tmp.path());
        Store::open(tmp.path()).unwrap();
        assert_eq!(
            fs::metadata(paths.messages()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(paths.log()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn torn_last_line_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        let store = Store::open(tmp.path()).unwrap();
        let mut first = store.append(draft()).unwrap();
        drop(store);
        let good = fs::read(&path).unwrap();
        first.id = "m2".parse().unwrap();
        let complete_json = serde_json::to_vec(&first).unwrap();
        for tail in [&b"{\"id\":\"m2"[..], b"{invalid}\n", &complete_json] {
            add_bytes(&path, tail);
            let recovered = Store::open(tmp.path()).unwrap();
            assert_eq!(recovered.last_number(), 1);
            assert_eq!(fs::read(&path).unwrap(), good);
        }
        let recovered = Store::open(tmp.path()).unwrap();
        assert_eq!(recovered.append(draft()).unwrap().id.to_string(), "m2");
        drop(recovered);
        assert_eq!(Store::open(tmp.path()).unwrap().last_number(), 2);
    }

    #[test]
    fn bad_middle_line_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        let store = Store::open(tmp.path()).unwrap();
        store.append(draft()).unwrap();
        let mut later = store.append(draft()).unwrap();
        drop(store);
        let mut bytes = fs::read(&path).unwrap();
        bytes.truncate(bytes.iter().position(|b| *b == b'\n').unwrap() + 1);
        later.id = "m3".parse().unwrap();
        bytes.extend_from_slice(b"{invalid}\n");
        serde_json::to_writer(&mut bytes, &later).unwrap();
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();

        let error = Store::open(tmp.path()).err().expect("bad middle line");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains(path.to_str().unwrap()));
        assert!(error.to_string().contains("line 2"));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    fn log_line(message: &Message) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(message).unwrap();
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn local_log_lines_keep_mains_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        drop(Store::open(tmp.path()).unwrap());
        // Captured from main's Message serializer before the origin field was added.
        let bytes = br#"{"id":"m1","from":"@ada","to":"reviewer","body":"first","reply_to":null,"blocker":false,"notice":false,"final_text":false,"at":5}
{"id":"m2","from":"@ada","to":"reviewer","body":"corrected","reply_to":null,"edits":"m1","blocker":false,"notice":false,"final_text":false,"at":6}
{"id":"m3","from":"@ada","to":"reviewer","body":"[Image #1]","reply_to":null,"blocker":false,"notice":false,"final_text":false,"images":[{"number":1,"media_type":"image/png","bytes":42}],"at":8,"sent_at":7}
{"id":"m4","from":"@ada","to":"reviewer","body":"check in","reply_to":null,"blocker":false,"notice":false,"final_text":false,"firing":{"schedule":"s3","for":"@ada","due":9,"try":1},"at":10}
"#;
        let mut expected: Vec<Message> = bytes
            .split_inclusive(|byte| *byte == b'\n')
            .map(|line| {
                let message: Message = serde_json::from_slice(line).unwrap();
                assert!(message.origin.is_none());
                assert_eq!(log_line(&message), line);
                message
            })
            .collect();
        fs::write(&path, bytes).unwrap();
        let store = Store::open(tmp.path()).unwrap();
        // Applying the edit marks its original withdrawn in memory, not in its log line.
        expected.first_mut().unwrap().withdrawn = true;
        assert_eq!(store.after(0), expected);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        let appended = store.append(draft()).unwrap();
        assert!(appended.origin.is_none());
        let saved = fs::read(path).unwrap();
        let line = saved.strip_prefix(bytes).unwrap();
        let json: serde_json::Value = serde_json::from_slice(line).unwrap();
        assert!(json.get("origin").is_none());
    }

    const PEER_LINE: &str = r#"{"id":"m1","from":"@ada@north","to":"reviewer","body":"hi","reply_to":null,"blocker":false,"notice":false,"final_text":false,"at":5,"origin":{"peer":"north","store":"0123456789abcdef0123456789abcdef","number":17}}
"#;

    #[test]
    fn a_log_line_with_an_origin_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        drop(Store::open(tmp.path()).unwrap());
        fs::write(path, PEER_LINE).unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let message = store.get(&"m1".parse().unwrap()).unwrap();
        assert_eq!(message.from.to_string(), "@ada@north");
        assert!(!message.from.is_local());
        let origin = message.origin.as_ref().unwrap();
        assert_eq!(origin.peer().as_str(), "north");
        assert_eq!(origin.store().as_str(), "0123456789abcdef0123456789abcdef");
        assert_eq!(origin.number().get(), 17);
        assert_eq!(log_line(&message), PEER_LINE.as_bytes());
    }

    #[test]
    fn a_bad_origin_in_a_middle_line_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        drop(Store::open(tmp.path()).unwrap());
        let second = PEER_LINE.replacen("\"m1\"", "\"m2\"", 1);
        let third = PEER_LINE.replacen("\"m1\"", "\"m3\"", 1);
        for (valid, invalid) in [
            (
                "0123456789abcdef0123456789abcdef",
                "0123456789abcdef0123456789abcde",
            ),
            (
                "0123456789abcdef0123456789abcdef",
                "0123456789abcdef0123456789abcdeF",
            ),
            ("\"number\":17", "\"number\":0"),
            ("\"north\"", "\"no/rth\""),
        ] {
            let bad = second.replacen(valid, invalid, 1);
            let bytes = format!("{PEER_LINE}{bad}{third}");
            fs::write(&path, &bytes).unwrap();
            let error = Store::open(tmp.path()).err().expect("bad origin");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{bad}");
            assert!(error.to_string().contains(path.to_str().unwrap()));
            assert!(error.to_string().contains("line 2"));
            assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
        }
    }

    #[test]
    fn parsed_last_line_with_invalid_id_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        let store = Store::open(tmp.path()).unwrap();
        let mut invalid = serde_json::to_value(store.append(draft()).unwrap()).unwrap();
        drop(store);
        let good = fs::read(&path).unwrap();
        for id in ["m1", "m3", "m02", "external"] {
            invalid["id"] = id.into();
            let mut bytes = good.clone();
            serde_json::to_writer(&mut bytes, &invalid).unwrap();
            bytes.push(b'\n');
            fs::write(&path, &bytes).unwrap();

            let error = Store::open(tmp.path()).err().expect(id);
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains(path.to_str().unwrap()));
            assert!(error.to_string().contains("line 2"));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn queries_use_message_ids_addresses_and_order() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.last_number(), 0);
        let person = Address::Person("ada".into());
        let reviewer = Address::Agent("reviewer".into());
        store.append(draft()).unwrap();
        store.append(draft()).unwrap();
        let reply = store
            .append(Draft {
                from: reviewer.clone(),
                to: person.clone(),
                reply_to: Some("m1".parse().unwrap()),
                ..draft()
            })
            .unwrap();
        store.append(draft()).unwrap();
        store.append(draft()).unwrap();

        assert_eq!(store.last_number(), 5);
        assert_eq!(store.get(&"m3".parse().unwrap()), Some(reply));
        assert!("m03".parse::<MessageId>().is_err());
        assert_eq!(store.get(&"m6".parse().unwrap()), None);
        assert!(store.answered_by(&"m1".parse().unwrap(), &reviewer));
        assert!(!store.answered_by(&"m1".parse().unwrap(), &person));
        assert!(!store.answered_by(&"m2".parse().unwrap(), &reviewer));
        assert_eq!(
            store
                .after(2)
                .into_iter()
                .map(|m| m.id.to_string())
                .collect::<Vec<_>>(),
            ["m3", "m4", "m5"]
        );
        assert!(store.after(5).is_empty());
        assert_eq!(
            store
                .select(&|m| m.from == person, usize::MAX)
                .0
                .into_iter()
                .map(|m| m.id.to_string())
                .collect::<Vec<_>>(),
            ["m1", "m2", "m4", "m5"]
        );
    }

    #[test]
    fn a_failed_edit_does_not_withdraw_the_original() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        let store = Store::open(tmp.path()).unwrap();
        let old = store.append(draft()).unwrap();
        store.state.lock().unwrap().log = File::open(path).unwrap();
        assert!(store
            .append_edit(old.id, "replacement".into(), None)
            .is_err());
        assert_eq!(store.last_number(), old.number());
        assert_eq!(store.get(&old.id).unwrap(), old);
        assert!(store.edits_after(0, &old.to).is_empty());
        drop(store);
        assert_eq!(Store::open(tmp.path()).unwrap().get(&old.id).unwrap(), old);
    }

    #[test]
    fn failed_append_with_failed_cut_needs_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Paths::at(tmp.path()).log();
        let store = Store::open(tmp.path()).unwrap();
        let first = store.append(draft()).unwrap();
        {
            let mut state = store.state.lock().unwrap();
            let read_only = File::open(&path).unwrap();
            let writable = std::mem::replace(&mut state.log, read_only);
            drop(state);
            assert!(store.append(draft()).is_err());
            store.state.lock().unwrap().log = writable;
        }
        assert!(store.append(draft()).is_err());
        assert_eq!(store.after(0), [first]);
        drop(store);
        let reopened = Store::open(tmp.path()).unwrap();
        assert_eq!(reopened.append(draft()).unwrap().id.to_string(), "m2");
    }

    #[test]
    fn a_follower_reads_on_from_its_cursor_a_bounded_batch_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path()).unwrap();
        let even = |m: &Message| m.number().is_multiple_of(2);
        assert_eq!(store.read_after(0, &even, 10), (vec![], 0));
        for _ in 0..(SCAN * 2 + 10) {
            store.append(draft()).unwrap();
        }
        let (picked, last) = store.select(&even, usize::MAX);
        assert_eq!((picked.len(), last), (SCAN + 5, (SCAN * 2 + 10) as u64));
        // The latest few only, across a batch's edge, oldest first; none at all for 0.
        let end = (SCAN * 2 + 10) as u64;
        let (picked, _) = store.select(&even, 8);
        let want: Vec<u64> = (0..8).map(|k| end - 14 + 2 * k).collect();
        assert_eq!(picked.iter().map(Message::number).collect::<Vec<_>>(), want);
        let (picked, _) = store.select(&|m| m.number() <= 3, 2);
        assert_eq!(
            picked.iter().map(Message::number).collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(store.select(&even, 0), (vec![], end));
        let numbers = |read: &[Message]| read.iter().map(Message::number).collect::<Vec<_>>();
        // At most `max`, and the cursor stops after the last one taken.
        let (read, next) = store.read_after(0, &even, 3);
        assert_eq!((numbers(&read), next), (vec![2, 4, 6], 6));
        // No more than SCAN looked at: the cursor moves on even when nothing is picked.
        let (read, next) = store.read_after(6, &|_| false, 10);
        assert_eq!((read.len(), next), (0, 6 + SCAN as u64));
        // Caught up.
        let end = (SCAN * 2 + 10) as u64;
        assert_eq!(store.read_after(end, &even, 10), (vec![], end));
        store.append(draft()).unwrap();
        let (read, next) = store.read_after(end, &|_| true, 10);
        assert_eq!((numbers(&read), next), (vec![end + 1], end + 1));
    }
}

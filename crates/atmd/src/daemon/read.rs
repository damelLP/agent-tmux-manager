//! Read the message store and the running-agent registry.

use super::channel::Scoped;
use super::{invalid_params, Daemon, Reply};
use crate::{images, seats::SeatStore};
use atm_core::address::Address;
use atm_core::id::{MessageId, SeatName, ValidId};
use atm_core::limits::MAX_LINE;
use atm_core::message::Message;
use atm_core::registry::Record;
use atm_core::seat::{ListEntry, SeatConfig};
use atm_protocol::{
    code, HistoryImageLine, HistoryImageParams, HistoryLine, HistoryParams, ListParams, ListResult,
    WireError,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_LAST: usize = 50;
const FOLLOW_POLL: Duration = Duration::from_millis(250);
/// The most messages a follower takes from the store at once.
const BATCH: usize = 64;

pub fn history(
    d: &Arc<Daemon>,
    from: Address,
    params: HistoryParams,
    out: &mut Reply,
) -> io::Result<()> {
    if params.with.len() > 2 {
        return out.error(invalid_params("history takes at most two addresses"));
    }
    let with: Vec<Address> = match params.with.iter().map(|s| Address::parse_wire(s)).collect() {
        Ok(with) => with,
        Err(error) => return out.error(invalid_params(error)),
    };
    if with.len() == 2 && !matches!(from, Address::Person(_)) {
        return out.error(WireError::new(
            code::REFUSED,
            "you can only read your own conversations",
        ));
    }
    let keep = |m: &Message| {
        can_read(&from, m)
            && match with.as_slice() {
                [] => true,
                [other] => m.between(&from, other),
                // More than two was refused above.
                [a, b, ..] => m.between(a, b),
            }
    };
    stream(d, params, keep, out)
}

/// A restricted channel reads only messages involving its listed guests or, if it speaks for the owner,
/// the owner. Apply this check on every message, also while following, so removing a guest revokes access.
pub(super) fn channel_history(
    d: &Arc<Daemon>,
    channel: &Scoped,
    owner: Option<&ValidId>,
    params: HistoryParams,
    out: &mut Reply,
) -> io::Result<()> {
    if params.with.len() > 2 {
        return out.error(invalid_params("history takes at most two addresses"));
    }
    let with: Vec<Address> = match params
        .with
        .iter()
        .map(|s| {
            if owner.is_some() {
                Address::parse_wire(s)
            } else {
                s.parse()
            }
        })
        .collect()
    {
        Ok(with) => with,
        Err(error) => return out.error(invalid_params(error)),
    };
    let owner = owner.map(|id| Address::Person(id.to_string()));
    let visible = |m: &Message| {
        // A firing is an internal instruction, not a message in a person's conversation.
        let for_owner = m.firing.is_none()
            && owner
                .as_ref()
                .is_some_and(|owner| &m.from == owner || &m.to == owner);
        for_owner || channel.can_read(d, m)
    };
    // Do not let a voice channel use the cursor lookup to confirm an unrelated message exists.
    if let Some(after) = params
        .after
        .filter(|_| owner.is_some() && params.last.is_none())
    {
        if !d.store().get(&after).is_some_and(|m| visible(&m)) {
            return out.error(super::not_found(format!("no message '{after}'")));
        }
    }
    let keep = |m: &Message| {
        visible(m)
            && match (with.as_slice(), &owner) {
                ([], _) => true,
                // The bridge uses one argument for the owner's thread, two for a guest's. Don't mix
                // their threads even when both people talk to the same agent.
                ([one], Some(owner)) => m.between(owner, one),
                ([one], None) => &m.from == one || &m.to == one,
                ([a, b, ..], _) => m.between(a, b),
            }
    };
    stream(d, params, keep, out)
}

/// Sends the messages `keep` picks: the latest ones or those after an id, then new ones if asked to follow.
fn stream(
    d: &Arc<Daemon>,
    params: HistoryParams,
    keep: impl Fn(&Message) -> bool,
    out: &mut Reply,
) -> io::Result<()> {
    if params.after.is_some() && params.last.is_some() {
        return out.error(invalid_params("give --after or --last, not both"));
    }
    if params.follow {
        // Bounded like every follower: one that stops reading is dropped, and nothing waits on it.
        out.follow(d.config().limits.follow_write)?;
    }
    let cursor = if let Some(after) = params.after {
        match since(d, after, &keep, out)? {
            Some(cursor) => cursor,
            None => return Ok(()),
        }
    } else {
        // A follower reads on from the newest message at the snapshot, even when --last 0 shows none of it.
        let (backlog, cursor) = d.store().select(&keep, params.last.unwrap_or(DEFAULT_LAST));
        for message in backlog {
            out.result(&HistoryLine::Message(message))?;
        }
        cursor
    };
    if params.follow {
        follow(d, cursor, keep, out)
    } else {
        out.result(&HistoryLine::End(true))
    }
}

/// Sends every message after `after` that `keep` picks, up to the newest at this moment, and returns that newest
/// one's number for a follower to read on from. `None`: refused, and the refusal is sent. An id the store does
/// not hold is refused, since a reader resuming from it (after the state was wiped, say) would otherwise wait in
/// silence for numbers that are already taken.
fn since(
    d: &Daemon,
    after: MessageId,
    keep: &dyn Fn(&Message) -> bool,
    out: &mut Reply,
) -> io::Result<Option<u64>> {
    if d.store().get(&after).is_none() {
        out.error(super::not_found(format!("no message '{after}'")))?;
        return Ok(None);
    }
    let newest = d.store().last_number();
    let mut cursor = after.number();
    while cursor < newest {
        let (messages, next) = d.store().read_after(cursor, keep, BATCH);
        if next == cursor {
            break;
        }
        cursor = next;
        for message in messages {
            out.result(&HistoryLine::Message(message))?;
        }
    }
    Ok(Some(cursor))
}

fn can_read(from: &Address, message: &Message) -> bool {
    matches!(from, Address::Person(_)) || message.involves(from)
}

/// Read a picture from the message archive, never from a path supplied by the caller.
pub(super) fn image(
    d: &Daemon,
    from: Address,
    params: HistoryImageParams,
    out: &mut Reply,
) -> io::Result<()> {
    if !matches!(from, Address::Person(_)) {
        return out.error(super::refused("only a person can read message pictures"));
    }
    if params.number == 0 {
        return out.error(invalid_params("picture numbers must be positive"));
    }
    let Some(message) = d.store().get(&params.id).filter(|m| can_read(&from, m)) else {
        return out.error(super::not_found(format!("no message {}", params.id)));
    };
    let Some(image) = message.images.iter().find(|i| i.number == params.number) else {
        return out.error(super::not_found(format!(
            "{} has no picture #{}",
            params.id, params.number
        )));
    };
    // A chunk takes less than half a wire line after encoding. Leave room for the JSON envelope
    // even if a client sends an unusually long request ID.
    const CHUNK: usize = MAX_LINE / 4;
    if serde_json::to_vec(&out.id)?.len() > MAX_LINE / 2 {
        return out.error(invalid_params("long request id"));
    }
    let data = match images::load(&d.config().paths.message_images(), message.id, image) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return out.error(super::not_found("stored picture is missing"));
        }
        Err(_) => return out.error(super::internal("cannot read stored picture")),
    };
    out.result(&HistoryImageLine::Image {
        media_type: image.media_type.clone(),
        bytes: image.bytes,
    })?;
    for chunk in data.chunks(CHUNK) {
        out.result(&HistoryImageLine::Chunk(STANDARD.encode(chunk)))?;
    }
    Ok(())
}

/// Sends what is stored after `cursor` and `keep` picks, as it comes. Nothing is queued for a follower: a store
/// append only moves the pulse, and the follower reads from the store itself, so one that is slow only falls behind,
/// at no cost to a sender, and one that stops reading is dropped by the write timeout.
fn follow(
    d: &Daemon,
    mut cursor: u64,
    keep: impl Fn(&Message) -> bool,
    out: &mut Reply,
) -> io::Result<()> {
    let changed = d.store().changed();
    let mut probe_at = Instant::now() + FOLLOW_POLL;
    loop {
        // Read before the store is: a message stored after this moves the pulse past it, so the wait below ends.
        let seen = changed.count();
        let (messages, next) = d.store().read_after(cursor, &keep, BATCH);
        let caught_up = next == cursor;
        cursor = next;
        for message in messages {
            out.result(&HistoryLine::Message(message))?;
            probe_at = Instant::now() + FOLLOW_POLL;
        }
        let now = Instant::now();
        // Unrelated traffic must not postpone the hang-up check.
        if now >= probe_at {
            if out.hung_up() {
                return Ok(());
            }
            probe_at = now + FOLLOW_POLL;
        }
        if caught_up {
            changed.wait(seen, probe_at.saturating_duration_since(now));
        }
    }
}

pub(super) fn list(d: &Daemon, params: ListParams) -> ListResult {
    let entries = entries(d, params.all);
    let ids = entries.iter().map(|entry| entry.id.clone()).collect();
    ListResult { ids, entries }
}

/// The seat attached to this run and its current settings. Older records can
/// refer to their seat by agent ID alone.
pub(super) fn seat_config(seats: &SeatStore, record: &Record) -> Option<(SeatName, SeatConfig)> {
    let name = record.seat.clone().or_else(|| {
        let fallback = SeatName::from(&record.id);
        seats.exists(&fallback).then_some(fallback)
    })?;
    let config = seats.load_config(&name).unwrap_or_default();
    Some((name, config))
}

/// The running agents, each with its seat's summary, and with `all` the seats not running; sorted by id.
pub fn entries(d: &Daemon, all: bool) -> Vec<ListEntry> {
    let seats = SeatStore::new(d.config().paths.clone());
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for record in d.registry().all().into_iter().flatten() {
        let (seat, summary) = match seat_config(&seats, &record) {
            Some((name, config)) => {
                seen.insert(name.to_string());
                (true, config.summary)
            }
            None => (false, String::new()),
        };
        seen.insert(record.id.to_string());
        entries.push(ListEntry {
            id: record.id.to_string(),
            running: true,
            seat,
            summary,
        });
    }
    if all {
        for name in seats.list_names().unwrap_or_default() {
            if seen.contains(name.as_str()) {
                continue;
            }
            let summary = seats
                .load_config(&name)
                .map(|cfg| cfg.summary)
                .unwrap_or_default();
            entries.push(ListEntry {
                id: name.to_string(),
                running: false,
                seat: true,
                summary,
            });
        }
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn a_remote_person_does_not_get_the_local_owners_read_access() {
        let message: Message = from_value(json!({
            "id": "m1", "from": "helper", "to": "reviewer", "body": "only here", "at": 1,
            "reply_to": null, "blocker": false, "notice": false,
        }))
        .unwrap();
        let owner = "@ada".parse().unwrap();
        let remote = from_value(json!("@ada@south")).unwrap();
        assert!(can_read(&owner, &message));
        assert!(!can_read(&remote, &message));
    }

    #[test]
    fn a_remote_person_is_not_a_local_picture_reader() {
        use super::super::schedule::Scheduler;
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let schedules = Scheduler::open(
            dir.path().join("schedules.json"),
            Duration::from_secs(1),
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .unwrap();
        let d = Daemon::for_test(dir.path(), schedules);
        for (name, code) in [("@ada", "not_found"), ("@ada@south", "refused")] {
            let (server, client) = UnixStream::pair().unwrap();
            let mut out = Reply {
                stream: &server,
                id: "image".to_owned(),
            };
            image(
                &d,
                from_value(json!(name)).unwrap(),
                HistoryImageParams {
                    id: "m1".parse().unwrap(),
                    number: 1,
                },
                &mut out,
            )
            .unwrap();
            let mut line = String::new();
            BufReader::new(client).read_line(&mut line).unwrap();
            let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(answer["error"]["code"], code);
        }
    }
}

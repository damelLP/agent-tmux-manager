//! What a client sees of the agents (status, a trace, a tool result's body), and what it may do about them:
//! interrupt a turn, and say how far a conversation has been shown.
//!
//! A person may see and do all of it. A `manage` agent sees full status, reads a trace of a few turns at a time
//! without following it, and interrupts. Its reading is bounded by its own grants, as starting an agent is: a trace
//! shows what tools read. Every other agent sees, of its peers, only what `atm list` prints (goal 9).
//!
//! A following connection holds no lock while it writes: it copies what changed, lets go, then writes, so a slow
//! client never holds up an agent's thread or another client.

use super::{agent, internal, invalid_params, not_found, refused, update, Daemon, Reply};
use super::{agent::INTERRUPT_WAIT, who::Via, Caller};
use crate::harness;
use crate::seats::SeatStore;
use crate::store::Store;
use crate::turns::Open;
use atm_core::address::{Address, AddressKind};
use atm_core::harness::Harness;
use atm_core::registry::{Record, Starter};
use atm_protocol::{
    code, AgentStatus, ContextUsage, Hold, InterruptParams, Interrupted, PeerOwed, SeenParams,
    SeenResult, StatusLine, StatusParams, StepBody, StepBodyParams, TraceLine, TraceParams,
    WireError, Work,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How often a following connection looks for a client that has hung up.
const POLL: Duration = Duration::from_millis(250);
/// Changes that come this close together go out as one status line.
const SETTLE: Duration = Duration::from_millis(50);
/// The most of a tool result's body sent, in bytes.
const BODY_LIMIT: usize = 64 * 1024;
/// The longest output line read back for a body.
const LINE_LIMIT: u64 = 32 * 1024 * 1024;
/// The most turns a `manage` agent reads at once: another agent's trace fills its own context.
const MANAGE_TURNS: usize = 3;
/// After a person's interrupt, what waits for the agent is held this long unless they write first (goal 4).
const HOLD: Duration = Duration::from_secs(120);

/// `caller` may read `id`'s trace and its tool results, which are its running record.
fn may_read(d: &Daemon, caller: &Caller, id: &str) -> Result<Record, WireError> {
    let record = running(d, id)?;
    caller.authorize_read(&record)?;
    harness::recorded_harness(&record.harness).map_err(refused)?;
    Ok(record)
}

/// How many trace lines are copied under the agent's lock at once.
const BATCH: usize = 64;

/// The most bytes of trace lines one read sends before what follows live.
const TRACE_BYTES: usize = 1024 * 1024;

fn running(d: &Daemon, id: &str) -> Result<Record, WireError> {
    // An id that is not a valid name has no entry, and is never turned into a path; a record must be the one it
    // is filed as, since a trace's reads go where the record says.
    id.parse()
        .ok()
        .and_then(|id| d.registry().get(&id).ok().flatten())
        .ok_or_else(|| not_found(format!("no agent {id} is running")))
}

/// One run's live state and its output file.
type Run = (Arc<Mutex<agent::Live>>, Option<Arc<File>>);

/// The name a trace gives `record`'s run: its launcher, which no later run shares.
fn run_name(record: &Record) -> String {
    format!("{}.{}", record.launcher.pid, record.launcher.start)
}

/// Refuses a request about a run, `asked`, that is no longer `record`'s.
fn same_run(record: &Record, asked: Option<&str>) -> Result<(), WireError> {
    match asked {
        Some(run) if run != run_name(record) => Err(not_found(format!(
            "{}'s run you are reading has ended",
            record.id
        ))),
        _ => Ok(()),
    }
}

/// What the daemon shows of `record`'s run, if atm messages its harness, and that run's output file. Only that
/// run: the one read was checked, and a later run of the same id may be another agent's.
fn live(d: &Daemon, record: &Record) -> Result<Run, WireError> {
    match d.router().agent(&record.id) {
        Some(handle) if handle.run() == record.launcher => {
            Ok((Arc::clone(handle.live()), handle.output().cloned()))
        }
        Some(_) => Err(not_found(format!("{} has been started again", record.id))),
        None => Err(refused(format!(
            "{} runs on {}, which atm does not follow",
            record.id, record.harness
        ))),
    }
}

fn lock(live: &Mutex<agent::Live>) -> std::sync::MutexGuard<'_, agent::Live> {
    live.lock().unwrap_or_else(PoisonError::into_inner)
}

/// For `me` only: the caller's own context, never a later run with the same id.
pub(super) fn own_context(d: &Daemon, record: &Record) -> Option<ContextUsage> {
    let (live, _) = live(d, record).ok()?;
    let live = lock(&live);
    live.context.filter(|_| !live.gone)
}

pub fn status(
    d: &Arc<Daemon>,
    caller: &Caller,
    via: &Via,
    params: StatusParams,
    out: &mut Reply,
) -> io::Result<()> {
    let from = caller.address();
    if !params.follow {
        return out.result(&status_line(d, caller, via, &from, &owed(d, &from)));
    }
    let follow_write = d.config().limits.follow_write;
    out.follow(follow_write)?;
    let watched = match caller.status_run(d) {
        Ok(Some(run)) => {
            let revision = super::auth::status_revision(&lock(run.live()), None);
            match revision {
                Ok(revision) => Some((run, revision)),
                Err(error) => return out.error(error),
            }
        }
        Ok(None) => None,
        Err(error) => return out.error(error),
    };
    let mut sent = None;
    // The owner stops being owed a peer's blockers while the link is switched off.
    let mut owing = None;
    loop {
        let count = d.changed().count();
        let key = (
            d.store().last_number(),
            d.seen().version(),
            d.peers().switch_version(),
        );
        let owed = match owing.take() {
            Some((at, owed)) if at == key => owed,
            _ => owed(d, &from),
        };
        let line = status_line(d, caller, via, &from, &owed);
        owing = Some((key, owed));
        let update = sent.as_ref() != Some(&line);
        if let Some((run, revision)) = &watched {
            let frame = update.then(|| out.result_frame(&line)).transpose()?;
            let deadline = Instant::now() + follow_write;
            match write_full_snapshot(out, run.live(), *revision, frame.as_deref(), |out| {
                out.wait_writable(deadline)
            })? {
                Ok(()) => {}
                Err(error) => return out.error(error),
            }
        } else if update {
            out.result(&line)?;
        }
        if update {
            sent = Some(line);
        }
        if d.changed().wait(count, POLL) != count {
            thread::sleep(SETTLE);
        }
        if out.hung_up() {
            return Ok(());
        }
    }
}

/// A frame only starts under the live lock, but a slow reader cannot block delivery under it.
fn write_full_snapshot(
    out: &mut Reply,
    live: &Mutex<agent::Live>,
    revision: u64,
    frame: Option<&[u8]>,
    wait_writable: impl Fn(&Reply) -> io::Result<()>,
) -> io::Result<Result<(), WireError>> {
    loop {
        let live = lock(live);
        if let Err(error) = super::auth::status_revision(&live, Some(revision)) {
            return Ok(Err(error));
        }
        let Some(frame) = frame else {
            return Ok(Ok(()));
        };
        let writing = out.start_frame(frame);
        drop(live);
        match writing {
            Ok(written) => {
                // A frame already started before the turn changed remains a valid stream frame.
                out.finish_frame(frame, written)?;
                return Ok(Ok(()));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                wait_writable(out)?
            }
            Err(error) => return Err(error),
        }
    }
}

/// Status, in `full` for a person or a manager, else stripped to what `atm list` prints.
fn status_line(d: &Daemon, caller: &Caller, via: &Via, from: &Address, owed: &Owed) -> StatusLine {
    let seats = SeatStore::new(d.config().paths.clone());
    let mut records: Vec<Record> = d.registry().all().into_iter().flatten().collect();
    records.sort_by(|a, b| a.id.cmp(&b.id));
    let unboxed = d.config().isolation.unboxed(&records);
    let full = caller.sees_full_status();
    let agents = records
        .into_iter()
        .map(|record| {
            let (open, hold, interrupt, context, untaken) = match live(d, &record) {
                Ok((live, _)) => {
                    let live = lock(&live);
                    let open = live.trace.open().cloned();
                    let untaken = live.untaken.clone();
                    (
                        open,
                        live.hold.clone(),
                        live.interrupt,
                        live.context,
                        untaken,
                    )
                }
                Err(_) => (None, None, false, None, Vec::new()),
            };
            let context = context.filter(|_| full);
            // Only the caller's own, oldest first.
            let mut untaken: Vec<_> = untaken
                .into_iter()
                .filter_map(|id| d.store().get(&id))
                // A firing set by the caller is not a message they sent.
                .filter(|message| &message.from == from && message.firing.is_none())
                .map(|message| message.id)
                .collect();
            untaken.sort_unstable();
            let work = match open {
                None => Work::Idle,
                Some(Open {
                    since,
                    step,
                    message,
                    from: sender,
                    schedule,
                    ..
                }) => Work::Working {
                    since,
                    step,
                    message: message.filter(|_| full),
                    from: sender.filter(|_| full),
                    schedule: schedule.filter(|_| full),
                },
            };
            let (summary, lead, manage) = super::read::seat_config(&seats, &record)
                .map(|(_, cfg)| (cfg.summary, cfg.lead.map(|id| id.to_string()), cfg.manage))
                .unwrap_or_else(|| {
                    let lead = match &record.started_by {
                        Some(Starter::Agent { id, .. }) => Some(id.to_string()),
                        _ => None,
                    };
                    (String::new(), lead, false)
                });
            AgentStatus {
                harness: record.harness,
                model: record.model,
                dir: full.then_some(record.dir),
                summary,
                work,
                context: context.and_then(|c| c.percent),
                context_tokens: context.map(|c| c.used),
                context_window: context.map(|c| c.window),
                interrupt,
                hold: hold.filter(|_| full).map(|hold| Hold {
                    by: hold.by,
                    until: hold.until,
                    kept: hold.kept.len(),
                }),
                blocked: owed
                    .blocked
                    .get(record.id.as_str())
                    .cloned()
                    .unwrap_or_default(),
                unseen: owed
                    .unseen
                    .get(record.id.as_str())
                    .copied()
                    .unwrap_or_default(),
                untaken: untaken.into_iter().map(|id| id.to_string()).collect(),
                lead,
                manage,
                id: record.id.to_string(),
            }
        })
        .collect();
    let section_names = seats
        .list_names()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let section = seats.load_config(&name).ok()?.section?;
            Some((name.to_string(), section))
        })
        .collect();
    let peer_holds = if matches!(from, Address::Person(name) if d.people().is_owner(name)) {
        d.peers().holds()
    } else {
        BTreeMap::new()
    };
    // This is just the owner terminal's line, not update details or a new permission for channels.
    let last = if matches!(via, Via::Owner) {
        update::status(d, caller, via)
            .ok()
            .and_then(|status| status.last)
    } else {
        None
    };
    let (last_update, last_update_run) =
        last.map_or((None, None), |last| (Some(last.line), last.run_id));
    StatusLine {
        agents,
        last_update,
        last_update_run,
        peer_owed: owed.peer_owed.clone(),
        peer_holds,
        unboxed,
        section_names,
    }
}

/// What the caller is owed: per agent, its open blockers to them (oldest first); per sender, how many messages to
/// them they have not been shown.
#[derive(Default)]
struct Owed {
    blocked: HashMap<String, Vec<String>>,
    unseen: HashMap<String, u64>,
    peer_owed: BTreeMap<String, PeerOwed>,
}

fn owed(d: &Daemon, me: &Address) -> Owed {
    let login = match me {
        Address::Person(login) => Some(login.as_str()),
        _ => None,
    };
    let owner = login.is_some_and(|login| d.people().is_owner(login));
    owed_in(
        d.store(),
        me,
        owner,
        |peer| d.peers().enabled(peer),
        |with| login.map(|login| d.seen().at(login, with)),
    )
}

/// `Owed` from `store`, with `seen` giving how far `me` has been shown a conversation (`None`: nothing is
/// counted as unseen). The owner keeps unread counts for all peers but sees blockers only from enabled peers.
fn owed_in(
    store: &Store,
    me: &Address,
    owner: bool,
    peer_enabled: impl Fn(&str) -> bool,
    seen: impl Fn(&str) -> Option<u64>,
) -> Owed {
    let mut answered = HashSet::new();
    let mut asked = Vec::new();
    let mut owed = Owed::default();
    let mut positions: HashMap<String, Option<u64>> = HashMap::new();
    store.each(&mut |m| {
        if &m.from == me && !m.withdrawn {
            answered.extend(m.answer_ids().copied());
        }
        let local = m.from.is_local();
        if &m.to != me || (!local && !owner) {
            return;
        }
        let with = m.from.to_string();
        if m.blocker && m.from.kind() == AddressKind::Agent {
            let can_answer = match &m.from {
                Address::Remote(remote) => peer_enabled(remote.peer()),
                _ => true,
            };
            if can_answer {
                asked.push((with.clone(), local, m.id));
            }
        }
        let at = *positions.entry(with.clone()).or_insert_with(|| seen(&with));
        if at.is_some_and(|at| m.number() > at) {
            if local {
                *owed.unseen.entry(with).or_default() += 1;
            } else {
                owed.peer_owed.entry(with).or_default().unseen += 1;
            }
        }
    });
    for (agent, local, id) in asked {
        if !answered.contains(&id) {
            let blocked = if local {
                owed.blocked.entry(agent).or_default()
            } else {
                &mut owed.peer_owed.entry(agent).or_default().blocked
            };
            blocked.push(id.to_string());
        }
    }
    owed
}

pub fn trace(
    d: &Arc<Daemon>,
    caller: &Caller,
    params: TraceParams,
    out: &mut Reply,
) -> io::Result<()> {
    let checked = may_read(d, caller, &params.id).and_then(|record| {
        same_run(&record, params.run.as_deref())?;
        let turns = match caller {
            Caller::Agent(..) if params.follow => return Err(refused(
                "a manage agent reads a trace without following it: it would fill your own context",
            )),
            Caller::Agent(..) => params.turns.min(MANAGE_TURNS),
            _ => params.turns,
        };
        Ok((live(d, &record)?.0, turns, run_name(&record)))
    });
    let (live, turns, run) = match checked {
        Ok(found) => found,
        Err(error) => return out.error(error),
    };
    if params.follow {
        out.follow(d.config().limits.follow_write)?;
    }
    out.result(&TraceLine::Run(run))?;
    // The agent's worker holds this lock to deliver and to read its output: what is sent is copied a batch at a
    // time, and written with the lock let go. Of the turns asked for, only the latest TRACE_BYTES go: a long turn
    // loses its earliest steps, which a Cut line after its first line says.
    let (span, mut cursor) = lock(&live).trace.span(turns, params.before);
    let (start, first) = lock(&live).trace.fit(span.clone(), TRACE_BYTES);
    for line in first {
        out.result(&line)?;
    }
    let mut at = start;
    while at < span.end {
        let batch = lock(&live).trace.lines(at, span.end, BATCH);
        if batch.is_empty() {
            break;
        }
        at += batch.len();
        for line in batch {
            out.result(&line)?;
        }
    }
    if !params.follow {
        return out.result(&TraceLine::End(true));
    }
    out.result(&TraceLine::Live(true))?;
    loop {
        let count = d.changed().count();
        let (batch, gone) = {
            let live = lock(&live);
            (live.trace.lines(cursor, usize::MAX, BATCH), live.gone)
        };
        let caught_up = batch.len() < BATCH;
        cursor += batch.len();
        for line in batch {
            out.result(&line)?;
        }
        if !caught_up {
            continue;
        }
        if gone {
            return out.result(&TraceLine::End(true));
        }
        d.changed().wait(count, POLL);
        if out.hung_up() {
            return Ok(());
        }
    }
}

pub fn step_body(
    d: &Daemon,
    caller: &Caller,
    params: StepBodyParams,
) -> Result<StepBody, WireError> {
    let StepBodyParams { id, step, run } = params;
    let record = may_read(d, caller, &id)?;
    same_run(&record, run.as_deref())?;
    let (live, output) = live(d, &record)?;
    let place = lock(&live).trace.result(step);
    let (offset, nth) =
        place.ok_or_else(|| not_found(format!("{id} has no tool result {step}")))?;
    let output = output.ok_or_else(|| not_found(format!("{id}'s output cannot be read")))?;
    let line = line_at(&output, offset).map_err(internal)?;
    let body = Harness::parse(&record.harness)
        .ok()
        .and_then(harness::dialect)
        .and_then(|dialect| dialect.tool_bodies()?.body(&line, nth))
        .ok_or_else(|| not_found(format!("{id}'s tool result {step} has no body to show")))?;
    let (body, truncated) = cut(body, BODY_LIMIT);
    Ok(StepBody {
        step,
        body,
        truncated,
    })
}

/// The output line that starts at `offset`. Read without moving the file's shared position.
fn line_at(output: &File, offset: u64) -> io::Result<String> {
    let mut line = Vec::new();
    BufReader::new(
        At {
            file: output,
            at: offset,
        }
        .take(LINE_LIMIT),
    )
    .read_until(b'\n', &mut line)?;
    Ok(String::from_utf8_lossy(&line).into_owned())
}

/// `file` read from `at` on, with positioned reads.
struct At<'a> {
    file: &'a File,
    at: u64,
}

impl Read for At<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = std::os::unix::fs::FileExt::read_at(self.file, buf, self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}

/// `text` cut to at most `limit` bytes on a character boundary, and whether it was cut.
fn cut(mut text: String, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

pub fn interrupt(
    d: &Daemon,
    caller: &Caller,
    params: InterruptParams,
) -> Result<Interrupted, WireError> {
    let InterruptParams { id } = params;
    let from = caller.address();
    if from == Address::Agent(id.clone()) {
        return Err(refused("you cannot interrupt your own turn"));
    }
    let record = running(d, &id)?;
    caller.authorize_interrupt(d, &record)?;
    harness::recorded_harness(&record.harness).map_err(refused)?;
    let hold = matches!(caller, Caller::Person(_));
    let held_until = hold.then(|| agent::now_ms().saturating_add(agent::millis(HOLD)));
    let answer = {
        let handle = d
            .router()
            .agent(&id)
            .ok_or_else(|| refused(agent::cannot_interrupt(&record.harness, &id)))?;
        if handle.run() != record.launcher {
            return Err(not_found(format!("{id} has been started again")));
        }
        // Given before the wait below starts, so the line is let go no later than this request gives up.
        let gives_up = agent::now_ms().saturating_add(agent::millis(INTERRUPT_WAIT));
        handle.interrupt(from, held_until, gives_up)
    };
    let gone = || not_found(format!("no agent {id} is running"));
    // The outcome comes once the harness answers the interrupt: success is its yes, whenever the turn then ends.
    match answer.ok_or_else(gone)?.recv_timeout(INTERRUPT_WAIT) {
        Ok(Ok((turn, kept))) => Ok(Interrupted {
            id,
            turn,
            held_until,
            kept,
        }),
        Ok(Err(error)) => Err(error),
        Err(RecvTimeoutError::Disconnected) => Err(gone()),
        Err(RecvTimeoutError::Timeout) => {
            let held = if hold {
                "; what waits for it stays held for you"
            } else {
                ""
            };
            Err(WireError::new(
                code::TIMEOUT,
                format!(
                    "{id} was asked to end its turn, and has not ended it after {}s{held}",
                    INTERRUPT_WAIT.as_secs()
                ),
            ))
        }
    }
}

pub fn seen(d: &Daemon, from: &Address, params: SeenParams) -> Result<SeenResult, WireError> {
    let Address::Person(login) = from else {
        return Err(refused("only a person keeps a place in a conversation"));
    };
    // Validate syntax before looking up a message. For the owner, a valid remote name uses the
    // stored other side, not an address made from the input.
    let local: Option<Address> = match params.with.parse() {
        Ok(with) => Some(with),
        Err(_)
            if d.people().is_owner(login)
                && matches!(Address::parse_wire(&params.with), Ok(Address::Remote(_))) =>
        {
            None
        }
        Err(error) => return Err(invalid_params(error)),
    };
    let up_to = &params.up_to;
    let message = up_to
        .parse()
        .ok()
        .and_then(|id| d.store().get(&id))
        .ok_or_else(|| not_found(format!("no message {up_to}")))?;
    let side = local.as_ref().unwrap_or_else(|| message.other_side(from));
    let with = side.to_string();
    if with != params.with || !message.between(from, side) {
        return Err(invalid_params(format!(
            "{up_to} is not in your conversation with {}",
            params.with
        )));
    }
    let local = side.is_local();
    if d.seen().mark(login, &with, message.id).map_err(internal)? {
        d.changed().bump();
    }
    let owed = owed(d, from);
    let unseen = if local {
        owed.unseen.get(&with).copied().unwrap_or(0)
    } else {
        owed.peer_owed.get(&with).map_or(0, |peer| peer.unseen)
    };
    Ok(SeenResult { unseen })
}

#[cfg(test)]
mod tests {
    use super::*;
    use atm_core::message::Draft;

    fn draft(from: &str, to: &str, blocker: bool, reply_to: Option<&str>) -> Draft {
        Draft {
            firing: None,
            from: from.parse().unwrap(),
            to: to.parse().unwrap(),
            body: "x".into(),
            reply_to: reply_to.map(|id| id.parse().unwrap()),
            blocker,
            fyi: false,
            notice: false,
            final_text: false,
            sent_at: None,
        }
    }

    #[test]
    fn a_full_status_follower_waits_for_space_and_rechecks_before_sending() {
        use crate::daemon::agent::TurnOrigin;
        use std::{io::Read, os::unix::net::UnixStream};
        for fence_while_full in [false, true] {
            let (server, mut client) = UnixStream::pair().unwrap();
            let mut out = Reply {
                stream: &server,
                id: "status".into(),
            };
            let limit = Duration::from_secs(5);
            out.follow(limit).unwrap();
            let live = Mutex::new(agent::Live {
                trace: Default::default(),
                hold: None,
                interrupt: false,
                context: None,
                untaken: Vec::new(),
                gone: false,
                firing: None,
                origin: TurnOrigin::Local,
                last_remote_turn: None,
            });
            let frame = b"next status frame\n";
            let mut filled = 0;
            loop {
                match out.start_frame(frame) {
                    Ok(n) => filled += n,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("could not fill the test socket: {error}"),
                }
            }
            assert!(filled > 0);
            let result = write_full_snapshot(&mut out, &live, 0, Some(frame), |out| {
                let mut run = live
                    .try_lock()
                    .expect("socket wait must not hold the run lock");
                if fence_while_full {
                    let peer = "south".parse().unwrap();
                    run.last_remote_turn = Some((1, peer));
                }
                drop(run);
                // The stopped reader drains its buffer only once the writer reaches backpressure.
                (&client).read_exact(&mut vec![0; filled])?;
                out.wait_writable(Instant::now() + limit)
            })
            .unwrap();
            client.set_nonblocking(true).unwrap();
            if fence_while_full {
                assert!(result.unwrap_err().message.contains("`south`"));
                assert_eq!(
                    client.read(&mut [0]).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            } else {
                result.unwrap();
                let mut got = [0; 18];
                client.read_exact(&mut got).unwrap();
                assert_eq!(&got, frame);
            }
        }
    }

    #[test]
    fn blocked_until_answered_and_unseen_after_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for d in [
            draft("chief", "@ada", true, None),        // m1: open blocker
            draft("chief", "@ada", true, None),        // m2: answered below
            draft("@ada", "chief", false, Some("m2")), // m3
            draft("chief", "@ada", false, None),       // m4
            draft("u1", "@ada", true, None),           // m5
            draft("chief", "@ana", true, None),        // m6: not mine
            draft("@ana", "@ada", false, None),        // m7
        ] {
            store.append(d).unwrap();
        }
        let me: Address = "@ada".parse().unwrap();
        let owed = owed_in(
            &store,
            &me,
            true,
            |_| false,
            |with| Some(if with == "chief" { 2 } else { 0 }),
        );
        assert_eq!(owed.blocked["chief"], ["m1"]);
        assert_eq!(owed.blocked["u1"], ["m5"]);
        assert_eq!(owed.blocked.len(), 2);
        assert_eq!(owed.unseen["chief"], 1, "m4, after the position at m2");
        assert_eq!(owed.unseen["u1"], 1);
        assert_eq!(owed.unseen["@ana"], 1);

        // An agent keeps no positions: nothing is unseen, but its blockers are still owed.
        let chief: Address = "chief".parse().unwrap();
        let owed = owed_in(&store, &chief, false, |_| false, |_| None);
        assert!(owed.unseen.is_empty() && owed.blocked.is_empty());
    }

    #[test]
    fn remote_senders_count_only_for_the_owner_and_keep_their_qualified_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for sender in ["chief@south", "@ada@south", "chief@old-south"] {
            store
                .append(Draft {
                    from: serde_json::from_value(serde_json::json!(sender)).unwrap(),
                    ..draft("chief", "@ada", true, None)
                })
                .unwrap();
        }
        let me: Address = "@ada".parse().unwrap();
        let enabled = |peer: &str| peer == "south";
        let owed = owed_in(&store, &me, true, enabled, |_| Some(0));
        assert!(owed.blocked.is_empty() && owed.unseen.is_empty());
        assert_eq!(owed.peer_owed["chief@south"].unseen, 1);
        assert_eq!(owed.peer_owed["chief@south"].blocked, ["m1"]);
        assert_eq!(owed.peer_owed["@ada@south"].unseen, 1);
        assert!(owed.peer_owed["@ada@south"].blocked.is_empty());
        assert_eq!(owed.peer_owed["chief@old-south"].unseen, 1);
        assert!(owed.peer_owed["chief@old-south"].blocked.is_empty());
        assert!(owed_in(&store, &me, false, enabled, |_| Some(0))
            .peer_owed
            .is_empty());
    }

    #[test]
    fn a_stop_notice_clears_all_of_its_blocker_markers() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let stopped = "worker".parse().unwrap();
        let first = store.append(draft("chief", "worker", true, None)).unwrap();
        let second = store.append(draft("chief", "worker", true, None)).unwrap();
        let remaining = store.append(draft("chief", "worker", true, None)).unwrap();
        let mut notice = draft("worker", "chief", false, None);
        notice.reply_to = Some(first.id);
        notice.notice = true;
        store
            .append_answer(notice, vec![second.id])
            .unwrap()
            .unwrap();
        assert_eq!(
            owed_in(&store, &stopped, false, |_| false, |_| None).blocked["chief"],
            [remaining.id.to_string()]
        );
    }

    #[test]
    fn a_body_is_cut_on_a_character() {
        assert_eq!(cut("abc".into(), 3), ("abc".into(), false));
        assert_eq!(cut("abcd".into(), 3), ("abc".into(), true));
        assert_eq!(cut("aé".into(), 2), ("a".into(), true));
    }
}

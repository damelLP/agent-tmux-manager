#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

mod support;
use support::agent_id;

use atm_core::address::Address;
use atm_core::harness::Harness;
use atm_core::message::{Draft, Message};
use atm_core::registry::Record;
use atmd::daemon::agent::{self, Ctx, Handle};
use atmd::harness::dialect;
use atmd::launcher::{pipe_size, pipe_unread};
use atmd::procid::Held;
use atmd::store::Store;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use support::{launch_scripted, sent_time, Sandbox};

const WAIT: Duration = Duration::from_secs(5);

struct Bench {
    sb: Sandbox,
    ctx: Ctx,
    delivered: mpsc::Receiver<Message>,
}

impl Bench {
    fn new(timeout: Duration) -> Self {
        // Copying a script while another test forks can briefly leave it open for writing at exec.
        let sb = with_script_lock(Sandbox::scripted);
        let store = Arc::new(Store::open(&sb.paths.root).unwrap());
        let (tx, delivered) = mpsc::channel();
        let ctx = Ctx {
            daemon: Default::default(),
            paths: sb.paths.clone(),
            store,
            atm: Path::new(env!("CARGO_BIN_EXE_atmd")).with_file_name("atm"),
            timeout,
            delivery: agent::Delivery::new(move |m| {
                let _ = tx.send(m.clone());
            }),
            changed: Arc::default(),
            firings: Arc::new(agent::NoFirings),
        };
        Self { sb, ctx, delivered }
    }

    fn launch(&self, id: &str) -> Record {
        with_script_lock(|| launch_scripted(&self.sb, id, "claude"))
    }

    fn spawn(&self, record: &Record, fresh: bool) -> Handle {
        agent::spawn(
            self.ctx.clone(),
            record,
            dialect(Harness::Claude).unwrap(),
            fresh,
        )
    }

    fn append(&self, id: &str, body: &str, blocker: bool) -> Message {
        self.ctx
            .store
            .append(Draft {
                firing: None,
                from: Address::Person("sender".into()),
                to: Address::Agent(id.into()),
                sent_at: None,
                body: body.into(),
                reply_to: None,
                blocker,
                fyi: false,
                notice: false,
                final_text: false,
            })
            .unwrap()
    }

    fn offer(&self, handle: &Handle, id: &str, body: &str, blocker: bool) -> Message {
        let m = self.append(id, body, blocker);
        assert!(handle.offer(&m));
        m
    }

    fn reply_within(&self, to: &Message, text: &str, notice: bool, wait: Duration) {
        let reply = self.delivered.recv_timeout(wait).unwrap();
        assert_eq!(self.ctx.store.get(&reply.id), Some(reply.clone()));
        assert_eq!(reply.from, to.to);
        assert_eq!(reply.to, to.from);
        assert_eq!(reply.reply_to, Some(to.id));
        assert_eq!(reply.body, text);
        // Nobody typed --blocker for it; it is urgent at delivery if `to` was a blocker.
        assert!(!reply.blocker);
        assert_eq!(reply.notice, notice);
        assert_eq!(reply.final_text, !notice);
    }

    fn reply(&self, to: &Message, text: &str) {
        self.reply_within(to, text, false, WAIT);
    }

    fn saved(&self, id: &str) -> Option<Value> {
        fs::read(self.ctx.paths.delivery(&agent_id(id)))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }

    /// Starts a turn on `x` held at a gate, slips a blocker in once the harness is in that turn, waits until the
    /// harness has received it, then lets the turn end. A fixed-length turn could end first on a slow machine.
    fn slip_into_held_turn(&self, handle: &Handle) -> (Message, Message) {
        let first = self.offer(handle, "x", "gate held ; say done", false);
        self.wait_for_turn("x", &first);
        wait_for(|| self.sb.dir.path().join("held.entered").is_file());
        let busy = || {
            self.sb
                .logged("in")
                .iter()
                .filter(|line| line.ends_with(" busy"))
                .count()
        };
        let before = busy();
        let slip = self.offer(handle, "x", "say side", true);
        wait_for(|| busy() > before);
        fs::write(self.sb.dir.path().join("held.release"), "").unwrap();
        (first, slip)
    }

    fn wait_for_turn(&self, id: &str, m: &Message) {
        // A persisted Taken event makes the test independent of scheduling between the two threads.
        wait_for(|| {
            self.saved(id)
                .is_some_and(|saved| saved["tracker"]["turn"]["starter"] == m.id.to_string())
        });
    }
}

fn with_script_lock<T>(f: impl FnOnce() -> T) -> T {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    f()
}

fn wait_for(mut met: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !met() {
        assert!(Instant::now() < end, "condition did not become true");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_message_gets_its_answer_stored() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "say hello", false);
    b.reply(&first, "hello");
    let next = b.offer(&handle, "x", "say bye", false);
    b.reply(&next, "bye");
    handle.halt();
    let got = b.sb.logged("got");
    assert_eq!(got.len(), 2);
    assert!(got[0].starts_with("[You are the agent \"x\"."));
    assert_eq!(
        got[1],
        format!("[{} from @sender, {}]", next.id, sent_time(next.at))
    );
}

#[test]
fn plain_messages_take_turns_in_order() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "work 300 ; say first", false);
    let second = b.offer(&handle, "x", "say second", false);
    let third = b.offer(&handle, "x", "say third", false);
    b.reply(&first, "first");
    b.reply(&second, "second");
    b.reply(&third, "third");
    handle.halt();
}

#[test]
fn a_blocker_is_slipped_into_a_running_turn() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let (first, slip) = b.slip_into_held_turn(&handle);
    b.reply(&first, "side\ndone");
    assert!(b.ctx.store.answered_by(&slip.id, &slip.to));
    handle.halt();
}

#[test]
fn a_slip_answered_by_reply_is_not_asked_again() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let (first, slip) = b.slip_into_held_turn(&handle);
    b.ctx
        .store
        .append(Draft {
            firing: None,
            from: slip.to.clone(),
            to: slip.from.clone(),
            body: "answered explicitly".into(),
            sent_at: None,
            reply_to: Some(slip.id),
            blocker: true,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap();
    b.reply(&first, "side\ndone");
    let next = b.offer(&handle, "x", "say next", false);
    b.reply(&next, "next");
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 3);
    assert_eq!(
        b.ctx
            .store
            .select(&|m| m.reply_to == Some(slip.id), usize::MAX)
            .0
            .len(),
        1
    );
}

#[test]
fn quiet_holds_a_blocker_until_the_timeout() {
    let timeout = Duration::from_millis(300);
    let b = Bench::new(timeout);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "work 1500 ; say done", false);
    b.wait_for_turn("x", &first);
    assert!(handle.quiet(Some(first.at + 10_000)));
    let sent = Instant::now();
    let slip = b.offer(&handle, "x", "say side", true);
    let suffix = format!("-{:012x}", slip.number());
    // `got` is logged at the fake's tool gap, even if the pipe was written too early.
    // The queued event measures receipt instead, while the tool is still running.
    wait_for(|| {
        fs::read_to_string(&x.output).unwrap().lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["state"] == "queued"
                    && event["command_uuid"]
                        .as_str()
                        .is_some_and(|id| id.ends_with(&suffix))
            })
        })
    });
    assert!(sent.elapsed() >= timeout - Duration::from_millis(1));
    b.reply(&first, "side\ndone");
    assert!(b.ctx.store.answered_by(&slip.id, &slip.to));
    handle.halt();
}

#[test]
fn state_survives_a_restart_mid_turn() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "work 800 ; say late", false);
    b.wait_for_turn("x", &first);
    handle.halt();
    let queued = b.append("x", "say queued while down", false);
    thread::sleep(Duration::from_secs(1));
    let handle = b.spawn(&x, false);
    b.reply(&first, "late");
    b.reply(&queued, "queued while down");
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 2);
    assert!(b.delivered.try_recv().is_err());
}

#[test]
fn replaying_a_result_that_already_reached_the_store_does_not_duplicate_it() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "work 400 ; say once", false);
    b.wait_for_turn("x", &first);
    let before_result = b.saved("x").unwrap();
    b.reply(&first, "once");
    handle.halt();
    // Crash window: the reply reached the durable store, but the checkpoint did not advance.
    fs::write(
        b.ctx.paths.delivery(&agent_id("x")),
        before_result.to_string(),
    )
    .unwrap();
    let handle = b.spawn(&x, false);
    let next = b.offer(&handle, "x", "say next", false);
    b.reply(&next, "next");
    handle.halt();
    assert_eq!(
        b.ctx
            .store
            .select(&|m| m.reply_to.as_ref() == Some(&first.id), usize::MAX)
            .0
            .len(),
        1
    );
    assert!(b.delivered.try_recv().is_err());
}

#[test]
fn a_reply_consumed_during_the_grace_period_is_not_written() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    b.spawn(&x, true).halt();
    let handle = b.spawn(&x, false);
    let consumed = b
        .ctx
        .store
        .append(Draft {
            firing: None,
            from: Address::Agent("other".into()),
            to: Address::Agent("x".into()),
            body: "say not into the pipe".into(),
            sent_at: None,
            reply_to: Some("m999".parse().unwrap()),
            blocker: true,
            fyi: false,
            notice: false,
            final_text: true,
        })
        .unwrap();
    handle.skip(consumed.number());
    let next = b.offer(&handle, "x", "say delivered", false);
    b.reply(&next, "delivered");
    handle.halt();
    let got = b.sb.logged("got");
    assert_eq!(got.len(), 1);
    assert!(got[0].starts_with("[You are the agent \"x\"."));
}

#[test]
fn a_restored_message_is_written_after_its_skip() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let taken = b
        .ctx
        .store
        .append(Draft {
            firing: None,
            from: Address::Agent("other".into()),
            to: Address::Agent("x".into()),
            body: "say handed back".into(),
            sent_at: None,
            reply_to: Some("m999".parse().unwrap()),
            blocker: true,
            fyi: false,
            notice: false,
            final_text: true,
        })
        .unwrap();
    handle.skip(taken.number());
    // A later message moves the mark further past the skipped one: offering that again would do nothing.
    let later = b.offer(&handle, "x", "say later", false);
    b.reply(&later, "later");
    assert!(handle.restore(&taken));
    let shown = format!(
        "[{} from other, {}, in reply to your m999. What you say at the end of this turn is sent to nobody; \
         to tell someone, run: {} send NAME \"text\"]",
        taken.id,
        sent_time(taken.at),
        b.ctx.atm.display()
    );
    wait_for(|| b.sb.logged("got").contains(&shown));
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 2);
}

#[test]
fn the_recovery_cut_cannot_split_append_from_skip() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    b.spawn(&x, true).halt();
    let handle = b.spawn(&x, false);
    b.ctx.delivery.synchronized(|| {
        let consumed = b
            .ctx
            .store
            .append(Draft {
                firing: None,
                from: Address::Agent("other".into()),
                to: Address::Agent("x".into()),
                body: "say not into the pipe".into(),
                sent_at: None,
                reply_to: Some("m999".parse().unwrap()),
                blocker: true,
                fyi: false,
                notice: false,
                final_text: true,
            })
            .unwrap();
        // Model routing being preempted after append until after the worker's recovery cut.
        thread::sleep(Duration::from_millis(1250));
        handle.skip(consumed.number());
    });
    let next = b.offer(&handle, "x", "say delivered", false);
    b.reply(&next, "delivered");
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 1);
}

#[test]
fn a_message_sent_during_the_grace_period_is_written_once() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    b.spawn(&x, true).halt();
    let handle = b.spawn(&x, false);
    let no_offer = b.append("x", "say in the registration gap", false);
    let offered = b.offer(&handle, "x", "say offered", false);
    b.reply(&no_offer, "in the registration gap");
    b.reply(&offered, "offered");
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 2);
}

#[test]
fn a_line_written_but_never_received_is_written_again() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let m = b.append("x", "say recovered", false);
    fs::write(
        b.ctx.paths.delivery(&agent_id("x")),
        json!({"run": x.launcher, "offset": 0, "dialect": "", "pending": [], "tracker": {
            "waiting": [], "written": [{"marker": "00000001-0000-4000-8000-000000000001",
                "id": m.id, "how": "Start", "intro": true, "received": false}],
            "turn": null, "quiet_until": null, "introduced": false, "seq": 1, "mark": 1,
            "refused": {}
        }})
        .to_string(),
    )
    .unwrap();
    let handle = b.spawn(&x, false);
    b.reply(&m, "recovered");
    handle.halt();
    assert_eq!(b.sb.logged("got").len(), 1);
}

#[test]
fn a_full_pipe_does_not_stall_another_agent() {
    let b = Bench::new(WAIT);
    let a = b.launch("a");
    let other = b.launch("b");
    let deaf = b.spawn(&a, true);
    let awake = b.spawn(&other, true);
    let first = b.offer(&deaf, "a", "deaf held", false);
    b.wait_for_turn("a", &first);
    wait_for(|| b.sb.dir.path().join("held.entered").is_file());
    // Fill the real FIFO after its reader has stopped, regardless of the pipe size the kernel allowed.
    let mut pipe = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&a.input)
        .unwrap();
    let capacity = pipe_size(&pipe).unwrap();
    assert_eq!(pipe_unread(&pipe).unwrap(), 0);
    pipe.write_all(&vec![b' '; capacity]).unwrap();
    let pending = b.offer(&deaf, "a", "say pending", true);
    let saved_as_pending = || {
        b.saved("a").is_some_and(|state| {
            state["tracker"]["mark"] == pending.number()
                && state["pending"].as_array().is_some_and(|p| !p.is_empty())
        })
    };
    wait_for(saved_as_pending);
    let fast = b.offer(&awake, "b", "say awake", false);
    b.reply(&fast, "awake");
    let halt = thread::spawn(move || deaf.halt());
    wait_for(|| halt.is_finished());
    halt.join().unwrap();
    assert!(saved_as_pending());
    // Neither success depended on the other harness draining any bytes.
    assert_eq!(pipe_unread(&pipe).unwrap(), capacity);
    awake.halt();
}

#[test]
fn gone_tells_every_waiting_sender_once() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    let handle = b.spawn(&x, true);
    let first = b.offer(&handle, "x", "gate stopping ; say eventual", false);
    b.wait_for_turn("x", &first);
    let waiting = b.offer(&handle, "x", "say waiting", false);
    for notice in [false, true] {
        let reply = b
            .ctx
            .store
            .append(Draft {
                firing: None,
                from: Address::Person("sender".into()),
                to: Address::Agent("x".into()),
                body: "not a request".into(),
                sent_at: None,
                reply_to: Some("m999".parse().unwrap()),
                blocker: false,
                fyi: false,
                notice,
                final_text: !notice,
            })
            .unwrap();
        assert!(handle.offer(&reply));
    }
    // No `offer`: the store is the only copy of this message when the agent stops.
    let unseen = b.append("x", "say unseen", true);
    handle.halt();
    let delivery = b.ctx.paths.delivery(&agent_id("x"));
    let saved = fs::read(&delivery).unwrap();
    agent::gone(&b.ctx, &agent_id("x"), None, true);
    // Simulate recovery after notices were committed, but before the delivery file was removed.
    fs::write(&delivery, saved).unwrap();
    let recovered = Ctx {
        store: Arc::new(Store::open(&b.ctx.paths.root).unwrap()),
        ..b.ctx.clone()
    };
    agent::gone(&recovered, &agent_id("x"), None, true);
    let received: Vec<_> = b.delivered.try_iter().collect();
    assert_eq!(received.len(), 1, "{received:?}");
    let notice = &received[0];
    assert!(notice.notice && !notice.blocker);
    assert_eq!(
        notice.reply_to,
        Some(unseen.id),
        "keeps the blocker's urgency"
    );
    assert_eq!(notice.from, first.to);
    assert_eq!(notice.to, first.from);
    assert_eq!(
        notice.body,
        format!(
            "x stopped before answering: {}, {}, {}",
            first.id, waiting.id, unseen.id
        )
    );
    for original in [first, waiting, unseen] {
        assert!(
            recovered.store.answered_by(&original.id, &notice.from),
            "{}",
            original.id
        );
    }
    assert!(!delivery.exists());
}

#[test]
fn a_dead_pipe_is_not_written() {
    let b = Bench::new(WAIT);
    let x = b.launch("x");
    Held::open(x.launcher)
        .unwrap()
        .unwrap()
        .signal(libc::SIGKILL)
        .unwrap();
    assert!(support::gone_within(x.agent.pid, WAIT));
    let handle = b.spawn(&x, true);
    let m = b.offer(&handle, "x", "say impossible", false);
    agent::gone(&b.ctx, &agent_id("x"), Some(handle), true);
    b.reply_within(&m, "x stopped before answering", true, WAIT);
    assert!(b.sb.logged("got").is_empty());
}

#[test]
fn early_harness_steps_preserve_the_plain_or_scheduled_turn_starter() {
    let b = Bench::new(WAIT);
    // Report a real step before the lifecycle event that identifies the input.
    support::write_executable(
        &b.sb.dir.path().join("bin/claude"),
        br#"#!/usr/bin/python3
import json, sys
for line in sys.stdin:
    marker = json.loads(line)["uuid"]
    print(json.dumps({"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}))
    print(json.dumps({"type":"command_lifecycle","state":"started","command_uuid":marker}))
    print(json.dumps({"type":"result","subtype":"success","result":"done"}), flush=True)
"#,
        0o755,
    );
    let record = b.launch("early");
    let handle = b.spawn(&record, true);
    let plain = b.offer(&handle, "early", "first", false);
    b.reply(&plain, "done");

    let scheduled = b
        .ctx
        .store
        .append(Draft {
            sent_at: None,
            firing: Some(atm_core::message::Firing {
                schedule: "s1".parse().unwrap(),
                for_: plain.from.clone(),
                due: plain.at,
                attempt: 1,
                check: None,
            }),
            from: plain.from.clone(),
            to: plain.to.clone(),
            body: "scheduled".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap();
    assert!(handle.offer_firing(&scheduled));
    b.reply(&scheduled, "done");
    wait_for(|| handle.firing().is_none());
    handle.halt();

    // Rebuilding from journal marks must retain attribution without adding a second turn.
    let resumed = b.spawn(&record, false);
    wait_for(|| resumed.live().lock().unwrap().trace.latest() == 2);
    let turns = resumed
        .live()
        .lock()
        .unwrap()
        .trace
        .lines(0, usize::MAX, 100);
    let starts: Vec<_> = turns
        .into_iter()
        .filter_map(|line| match line {
            atm_protocol::TraceLine::Turn(t) => Some((t.message, t.schedule)),
            _ => None,
        })
        .collect();
    assert_eq!(
        starts,
        [
            (Some(plain.id.to_string()), None),
            (Some(scheduled.id.to_string()), Some("s1".into()))
        ]
    );
    resumed.halt();
}

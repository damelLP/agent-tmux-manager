use super::pipe_writer::{Pending, DEFAULT_CAPACITY};
use super::*;
use crate::store::Store;
use crate::turns::Trace;
use crate::{daemon::Daemon, launcher};
use atm_core::id::MessageId;
use atm_core::{message::Draft, paths::Paths, render::FiringNow};
use libc::PIPE_BUF;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;
use std::thread;

struct Fifo {
    _dir: tempfile::TempDir,
    paths: Paths,
    record: Record,
    reader: File,
}

impl Fifo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let run = ProcId { pid: 1, start: 2 };
        let record = Record {
            id: "x".parse().unwrap(),
            harness: "claude".into(),
            model: None,
            effort: None,
            dir: dir.path().into(),
            args: vec![],
            wrapper: vec![],
            launcher: run,
            agent: run,
            input: paths.input(&"x".parse().unwrap()),
            output: paths.output(&"x".parse().unwrap()),
            manage: false,
            sandbox: Default::default(),
            unboxed: false,
            grants: Default::default(),
            seat: None,
            started_by: None,
            skills: Vec::new(),
            mcps: Vec::new(),
        };
        fs::create_dir_all(paths.agent(&"x".parse().unwrap())).unwrap();
        File::create(&record.output).unwrap();
        assert!(Command::new("mkfifo")
            .arg(&record.input)
            .status()
            .unwrap()
            .success());
        let reader = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&record.input)
            .unwrap();
        Self {
            _dir: dir,
            paths,
            record,
            reader,
        }
    }

    fn seat(mut self, lead: Option<&str>) -> Self {
        let seat: SeatName = self.record.id.as_str().parse().unwrap();
        fs::create_dir_all(self.paths.seat(&seat)).unwrap();
        let config = lead.map_or_else(String::new, |lead| format!("lead = '{lead}'\n"));
        fs::write(self.paths.seat_config(&seat), config).unwrap();
        self.record.seat = Some(seat);
        self
    }

    fn worker(&self, fresh: bool) -> Worker {
        self.worker_with(Box::new(atm_claude_adapter::Claude::default()), fresh)
    }

    fn worker_with(&self, dialect: Box<dyn Dialect>, fresh: bool) -> Worker {
        self.worker_firings(dialect, fresh, Arc::new(NoFirings))
    }

    fn worker_firings(
        &self,
        dialect: Box<dyn Dialect>,
        fresh: bool,
        firings: Arc<dyn Firings>,
    ) -> Worker {
        Worker::open(
            Ctx {
                daemon: Default::default(),
                paths: self.paths.clone(),
                store: Arc::new(Store::open(&self.paths.root).unwrap()),
                atm: PathBuf::from("/unused/atm"),
                timeout: Duration::from_secs(5),
                delivery: Delivery::new(|_| {}),
                changed: Arc::default(),
                firings,
            },
            &self.record,
            dialect,
            fresh,
            Arc::new(Mutex::new(Live {
                trace: Trace::default(),
                hold: None,
                interrupt: false,
                context: None,
                untaken: Vec::new(),
                gone: false,
                firing: None,
                origin: super::TurnOrigin::Unknown,
                last_remote_turn: None,
            })),
        )
        .unwrap()
        .0
    }

    fn drain(&mut self, out: &mut Vec<u8>) {
        assert_eq!(
            self.reader.read_to_end(out).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[cfg(feature = "agy")]
    fn agy(&self, fresh: bool) -> Worker {
        self.worker_with(Box::new(atm_agy_adapter::Agy::default()), fresh)
    }

    fn read_pipe(&mut self) -> String {
        let mut bytes = Vec::new();
        self.drain(&mut bytes);
        String::from_utf8(bytes).unwrap()
    }

    fn agy_output(&self, worker: &mut Worker, lines: &str) {
        writeln!(
            OpenOptions::new()
                .append(true)
                .open(&self.record.output)
                .unwrap(),
            "{lines}"
        )
        .unwrap();
        worker.read_output(false).unwrap();
    }
}

fn offer_blocker(w: &mut Worker, body: &str) -> MessageId {
    offer(w, body, true)
}

fn offer(w: &mut Worker, body: &str, blocker: bool) -> MessageId {
    offer_message(w, body, blocker, false)
}

fn offer_message(w: &mut Worker, body: &str, blocker: bool, fyi: bool) -> MessageId {
    let message = w
        .ctx
        .store
        .append(Draft {
            firing: None,
            sent_at: None,
            from: Address::Person("sender".into()),
            to: w.me.clone(),
            body: body.into(),
            reply_to: None,
            blocker,
            fyi,
            notice: false,
            final_text: false,
        })
        .unwrap();
    let (id, at) = (message.id, message.at);
    w.apply(Note::Offer(message)).unwrap();
    let facts = Inbox {
        ctx: &w.ctx,
        me: &w.me,
    };
    let actions = w.state.tracker.due(at, 5_000, &facts);
    w.actions(actions).unwrap();
    id
}

fn held_notices(w: &Worker) -> Vec<Message> {
    w.ctx
        .store
        .after(0)
        .into_iter()
        .filter(|m| m.notice)
        .collect()
}

fn take(w: &mut Worker, id: MessageId) {
    let marker = w.state.tracker.marker_for(id).unwrap().to_owned();
    w.track_event(Event::Taken { marker }).unwrap();
}

#[test]
fn a_held_delivery_notifies_only_its_lead_and_only_once() {
    let fifo = Fifo::new().seat(Some("chief"));
    let mut w = fifo.worker(true);
    offer(&mut w, "do not copy this message into the notice", false);
    w.observe_delivery(10).unwrap();
    w.observe_delivery(10 + held::HELD_MS - 1).unwrap();
    assert!(held_notices(&w).is_empty());
    w.observe_delivery(10 + held::HELD_MS).unwrap();
    w.observe_delivery(10 + 2 * held::HELD_MS).unwrap();
    let notices = held_notices(&w);
    let [notice] = notices.as_slice() else {
        panic!("expected one notice: {notices:?}")
    };
    assert_eq!(notice.to, Address::Agent("chief".into()));
    assert_eq!(notice.body, "Delivery to seat x has been held for at least 15 minutes: input is waiting to be written to the harness pipe.");
    assert_eq!(notice.reply_to, None);
}

#[test]
fn a_seat_without_a_lead_notifies_the_owner_and_reports_a_busy_harness() {
    let fifo = Fifo::new().seat(None);
    let mut w = fifo.worker(true);
    w.state.tracker.begin_own();
    // The current turn can't take a slip in this test. The new wake still waits in the tracker.
    let m = w
        .ctx
        .store
        .append(Draft {
            from: Address::Person("sender".into()),
            to: w.me.clone(),
            body: "next".into(),
            firing: None,
            sent_at: None,
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap();
    w.state.tracker.offer(&m);
    w.observe_delivery(1).unwrap();
    w.observe_delivery(1 + held::HELD_MS).unwrap();
    let notices = held_notices(&w);
    let [notice] = notices.as_slice() else {
        panic!("expected one notice: {notices:?}")
    };
    assert_eq!(
        notice.to,
        Address::Person(crate::procid::own_login().unwrap())
    );
    assert!(notice.body.ends_with("the harness is busy."));
}

#[test]
fn a_quick_delivery_and_passive_fyi_do_not_notify() {
    let fifo = Fifo::new().seat(Some("chief"));
    let mut w = fifo.worker(true);
    let id = offer(&mut w, "quick", false);
    w.write_pending().unwrap();
    w.observe_delivery(1).unwrap();
    take(&mut w, id);
    offer_message(&mut w, "passive FYI", false, true);
    w.observe_delivery(2).unwrap();
    w.observe_delivery(1 + 2 * held::HELD_MS).unwrap();
    assert!(held_notices(&w).is_empty());
}

#[test]
fn acceptance_ends_a_spell_even_when_another_wake_is_waiting() {
    let fifo = Fifo::new().seat(Some("chief"));
    let mut w = fifo.worker(true);
    let first = offer(&mut w, "first", false);
    let second = offer(&mut w, "second", false);
    w.write_pending().unwrap();
    w.observe_delivery(1).unwrap();
    w.observe_delivery(1 + held::HELD_MS).unwrap();
    take(&mut w, first);
    assert!(w.state.tracker.untaken_wakes().any(|id| id == second));
    w.observe_delivery(2 + held::HELD_MS).unwrap();
    w.observe_delivery(1 + 2 * held::HELD_MS).unwrap();
    assert_eq!(held_notices(&w).len(), 1);
    w.observe_delivery(2 + 2 * held::HELD_MS).unwrap();
    assert_eq!(held_notices(&w).len(), 2);
}

#[test]
fn a_cancelled_last_firing_does_not_age_or_silence_the_next_wake() {
    for notified in [false, true] {
        let fifo = Fifo::new().seat(Some("chief"));
        let firings = Arc::new(Switch::default());
        let mut w = fifo.worker_firings(
            Box::new(atm_claude_adapter::Claude::default()),
            true,
            firings.clone(),
        );
        w.state.tracker.begin_own();
        let alarm = store_test_firing(&w);
        w.apply(Note::Firing(alarm)).unwrap();
        w.observe_delivery(1).unwrap();
        let due = 1 + held::HELD_MS;
        if notified {
            w.observe_delivery(due).unwrap();
        }
        firings
            .unwanted
            .store(true, std::sync::atomic::Ordering::SeqCst);

        // Both changes happen before the worker's next observation: it never samples an empty queue.
        offer(&mut w, "new inbox work", false);
        let next = due + 1;
        w.observe_delivery(next).unwrap();
        assert_eq!(held_notices(&w).len(), usize::from(notified));
        w.observe_delivery(next + held::HELD_MS).unwrap();
        assert_eq!(held_notices(&w).len(), usize::from(notified) + 1);
    }
}

#[test]
fn continuous_backlog_and_an_edit_keep_the_original_spell() {
    let fifo = Fifo::new().seat(Some("chief"));
    let firings = Arc::new(Switch::default());
    let mut w = fifo.worker_firings(
        Box::new(atm_claude_adapter::Claude::default()),
        true,
        firings.clone(),
    );
    w.state.tracker.begin_own();
    let alarm = store_test_firing(&w);
    w.apply(Note::Firing(alarm)).unwrap();
    w.observe_delivery(1).unwrap();

    // The new wake overlapped the firing. Cancelling that firing and editing the wake
    // in its slot must not restart the timer, even before the next observation.
    let id = offer(&mut w, "old text", false);
    firings
        .unwanted
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let replacement = w
        .ctx
        .store
        .append_edit(id, "new text".into(), None)
        .unwrap();
    let replacement_id = replacement.id;
    w.apply(Note::Offer(replacement)).unwrap();
    w.dispatch(1 + held::HELD_MS).unwrap();
    assert_eq!(
        w.state.tracker.untaken_wakes().collect::<Vec<_>>(),
        [replacement_id]
    );
    w.observe_delivery(1 + held::HELD_MS).unwrap();
    assert_eq!(held_notices(&w).len(), 1);
}

#[test]
fn recovery_before_and_after_the_notice_append_preserves_one_spell() {
    let fifo = Fifo::new().seat(Some("chief"));
    let mut w = fifo.worker(true);
    offer(&mut w, "still waiting", false);
    w.observe_delivery(1).unwrap();
    drop(w);

    let mut w = fifo.worker(false);
    let before = fs::read(&w.path).unwrap();
    w.observe_delivery(1 + held::HELD_MS).unwrap();
    assert_eq!(held_notices(&w).len(), 1);
    // Simulate atmd exiting after the append was durable but before saving `noticed`.
    fs::write(&w.path, before).unwrap();
    let seat = w.seat.as_ref().unwrap();
    fs::write(fifo.paths.seat_config(seat), "lead = 'other'\n").unwrap();
    drop(w);

    let mut w = fifo.worker(false);
    w.observe_delivery(2 + held::HELD_MS).unwrap();
    let notices = held_notices(&w);
    let [notice] = notices.as_slice() else {
        panic!("expected one notice: {notices:?}")
    };
    assert_eq!(notice.to, Address::Agent("chief".into()));
    assert!(serde_json::to_value(notice)
        .unwrap()
        .get("incident")
        .is_none());
    let saved = fs::read_to_string(fifo.paths.log()).unwrap();
    let line: serde_json::Value = serde_json::from_str(saved.lines().last().unwrap()).unwrap();
    assert_eq!(
        line["incident"],
        serde_json::json!({"kind": "held_delivery", "seat": "x", "at": 1 + held::HELD_MS})
    );
}

#[test]
fn a_full_status_stream_detects_a_complete_remote_turn_between_snapshots() {
    use super::super::auth::status_revision;
    use crate::store::PeerAppend;
    let fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    let earlier = status_revision(&worker.trace.lock(), None).unwrap();
    let origin = serde_json::from_value(serde_json::json!({
        "peer":"south", "store":"0123456789abcdef0123456789abcdef", "number":1,
    }))
    .unwrap();
    let PeerAppend::Stored(message) = worker
        .ctx
        .store
        .append_peer(
            Draft {
                from: Address::parse_wire("@ada@south").unwrap(),
                to: worker.me.clone(),
                body: "quick question".into(),
                reply_to: None,
                blocker: false,
                fyi: false,
                notice: false,
                final_text: false,
                firing: None,
                sent_at: None,
            },
            origin,
        )
        .unwrap()
    else {
        panic!("expected a stored received message")
    };
    worker.state.tracker.offer(&message);
    let facts = Inbox {
        ctx: &worker.ctx,
        me: &worker.me,
    };
    let actions = worker.state.tracker.due(message.at, 5_000, &facts);
    worker.actions(actions).unwrap();
    let marker = worker.state.pipe.pending[0].marker.clone();
    worker.track_event(Event::Taken { marker }).unwrap();
    worker
        .track_event(Event::Answered {
            text: "quick answer".into(),
            error: None,
        })
        .unwrap();
    let live = worker.trace.lock();
    assert_eq!(live.origin, TurnOrigin::Local);
    assert!(status_revision(&live, Some(earlier))
        .unwrap_err()
        .message
        .contains("`south`"));
    assert_ne!(status_revision(&live, None).unwrap(), earlier);
}

#[test]
fn turn_ledger_is_committed_once_and_trace_rebuilds_even_without_steps() {
    let fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    let id = offer(&mut worker, "question", false);
    let marker = worker.state.pipe.pending[0].marker.clone();
    worker.track_event(Event::Taken { marker }).unwrap();
    let usage = TurnUsage {
        model: Some("test-model".into()),
        calls: Some(1),
        input: Some(120),
        cache_read: Some(0),
        output: Some(10),
        context: Some(120),
        cost: Some(0.42),
        ..TurnUsage::default()
    };
    worker
        .track(
            Event::Answered {
                text: "answer".into(),
                error: None,
            },
            Some(usage.clone()),
        )
        .unwrap();
    worker.state.tracker.begin_own();
    worker.trace.begin(None, None, None).unwrap();
    worker
        .track_event(Event::Answered {
            text: "own answer".into(),
            error: None,
        })
        .unwrap();
    let path = fifo.paths.root.join("turns.jsonl");
    assert!(
        !path.exists(),
        "no ledger write before the marks are committed"
    );
    worker.checkpoint().unwrap();
    worker.checkpoint().unwrap();
    let before = fs::read_to_string(&path).unwrap();
    let rows: Vec<serde_json::Value> = before
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["how"], "answered");
    assert_eq!(rows[0]["agent"], "x");
    assert_eq!(rows[0]["harness"], "claude");
    assert_eq!(rows[0]["from"], "@sender");
    assert_eq!(rows[0]["message"], id.to_string());
    assert_eq!(rows[0]["model"], "test-model");
    assert_eq!(rows[0]["cache_read"], 0, "a reported zero is known");
    assert_eq!(rows[0]["cost"], 0.42);
    assert!(!rows[0].as_object().unwrap().contains_key("sub_tokens"));
    assert!(rows[0]["ended"].as_u64().unwrap() >= rows[0]["began"].as_u64().unwrap());
    assert_eq!(
        rows[1].as_object().unwrap().len(),
        5,
        "only required fields: {}",
        rows[1]
    );

    let live_trace = worker.trace.lock().trace.read(2, None);
    drop(worker);
    let mut resumed = fifo.worker(false);
    resumed.rebuild().unwrap();
    resumed.checkpoint().unwrap();
    assert_eq!(resumed.trace.lock().trace.read(2, None), live_trace);
    let ends: Vec<_> = live_trace
        .0
        .into_iter()
        .filter_map(|line| match line {
            atm_protocol::TraceLine::Ended(end) => Some(end.usage),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [Some(usage), None]);
    assert_eq!(fs::read_to_string(path).unwrap(), before);
}

#[test]
fn worker_restart_boundary_preserves_the_next_buffered_output_line() {
    let fifo = Fifo::new();
    let mut prior = fifo.worker(true);
    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    let assistant = |n| {
        serde_json::json!({
            "type":"assistant",
            "message":{"id":format!("call-{n}"),"content":[{"type":"text","text":format!("turn {n}")}]}
        })
    };
    let result =
        |total| serde_json::json!({"type":"result","subtype":"success","total_cost_usd":total});
    writeln!(out, "{}", assistant(1)).unwrap();
    prior.read_output(false).unwrap();
    assert!(prior.state.tracker.open());
    let (ready, boundary) = mpsc::channel();
    prior.apply(Note::Restart(ready)).unwrap();
    writeln!(out, "{}", result(0.25)).unwrap();
    let cursor = out.metadata().unwrap().len();
    writeln!(out, "{}\n{}", assistant(2), result(0.75)).unwrap();
    prior.read_output(false).unwrap();
    boundary.try_recv().unwrap();
    assert_eq!(
        prior.state.offset, cursor,
        "the first result line, but no line beyond it"
    );
    prior.checkpoint().unwrap();
    assert_eq!(prior.trace.lock().trace.latest(), 1);
    drop(prior);

    let mut successor = fifo.worker(false);
    successor.rebuild().unwrap();
    assert_eq!(successor.state.offset, cursor);
    successor.read_output(true).unwrap();
    successor.checkpoint().unwrap();
    assert_eq!(successor.state.offset, out.metadata().unwrap().len());
    assert_eq!(successor.trace.lock().trace.latest(), 2);
    let log = fs::read_to_string(fifo.paths.root.join("turns.jsonl")).unwrap();
    let costs: Vec<_> = log
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()["cost"].as_f64())
        .collect();
    assert_eq!(costs, [Some(0.25), Some(0.50)]);
}

#[test]
fn parking_checkpoints_the_result_line_and_its_usage_together() {
    use crate::daemon::{schedule::Scheduler, Daemon};

    let mut fifo = Fifo::new();
    fifo.record.seat = Some("x".parse().unwrap());
    let minute = Duration::from_secs(60);
    let schedules = Scheduler::open(
        fifo.paths.root.join("schedules.json"),
        minute,
        minute,
        minute,
    )
    .unwrap();
    let daemon = Arc::new(Daemon::for_test(&fifo.paths.root, schedules));
    let mut w = fifo.worker(true);
    w.ctx.daemon = Arc::downgrade(&daemon);
    w.login = Some(PathBuf::from("login"));
    offer(&mut w, "question", false);
    let marker = w.state.pipe.pending[0].marker.clone();
    w.track_event(Event::Taken { marker }).unwrap();
    w.checkpoint().unwrap();

    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    writeln!(out, r#"{{"type":"assistant","session_id":"s1","is_api_error_message":true,"api_error":"usage_limit_reached","api_error_params":{{"rate_limit_info":{{"status":"rejected","rateLimitType":"five_hour"}}}}}}"#).unwrap();
    writeln!(out, r#"{{"type":"result","session_id":"s1","subtype":"success","is_error":true,"api_error":"usage_limit_reached","total_cost_usd":0.25}}"#).unwrap();
    let cursor = out.metadata().unwrap().len();
    writeln!(
        out,
        r#"{{"type":"result","session_id":"s1","subtype":"success","total_cost_usd":0.75}}"#
    )
    .unwrap();
    w.read_output(false).unwrap();

    let saved = load(&w.path).unwrap().unwrap();
    assert!(saved.parked.is_some());
    assert_eq!(saved.offset, cursor);
    assert_eq!(saved.marks, w.trace.journal_len());
    let row: serde_json::Value =
        serde_json::from_slice(&fs::read(fifo.paths.root.join("turns.jsonl")).unwrap()).unwrap();
    assert_eq!(row["how"], "error");
    assert_eq!(row["cost"], 0.25);
}

fn fake_claude(d: &mut Daemon, script: &str) {
    let run = d.config().paths.run();
    fs::create_dir_all(&run).unwrap();
    let program = run.join("fake-claude");
    // Write in a separate process so a concurrent test fork cannot inherit an fd that
    // holds the new executable open for writing (ETXTBSY on exec).
    assert!(Command::new("/bin/sh")
        .args([
            "-c",
            r#"set -eu; umask 077; printf '%s\n' '#!/bin/sh' "$2" > "$1"; chmod u+x "$1""#,
            "write-fake-claude",
        ])
        .arg(&program)
        .arg(script)
        .status()
        .unwrap()
        .success());
    d.usage.claude_program = Some(program);
}

struct RefusalProbe {
    daemon: Arc<Daemon>,
    login: PathBuf,
    release: Option<File>,
    _dir: tempfile::TempDir,
}

impl Drop for RefusalProbe {
    fn drop(&mut self) {
        // The refusal waiter can return before the detached probe reaps fake Claude. Queue
        // the release even if Claude has not opened the FIFO yet, then wait for probe cleanup
        // before removing the FIFO. This also runs when an assertion unwinds the test.
        if let Some(release) = &mut self.release {
            let _ = release.write_all(b"\n");
        }
        self.daemon.usage.wait_for_claude_probe(&self.login);
    }
}

fn weekly_overage_refusal(
    mut fifo: Fifo,
    setup: impl FnOnce(&mut Daemon, &Path) -> Option<File>,
) -> (RefusalProbe, PathBuf, PathBuf, u64) {
    use crate::daemon::schedule::Scheduler;
    use serde_json::json;

    fifo.record.seat = Some("x".parse().unwrap());
    let minute = Duration::from_secs(60);
    let schedules = Scheduler::open(
        fifo.paths.root.join("schedules.json"),
        minute,
        minute,
        minute,
    )
    .unwrap();
    let mut daemon = Daemon::for_test(&fifo.paths.root, schedules);
    let [b, a] = [
        fifo.paths.root.join("login-b"),
        fifo.paths.root.join("login-a"),
    ];
    let release = setup(&mut daemon, &b);
    let mut w = fifo.worker(true);
    let probe = RefusalProbe {
        daemon: Arc::new(daemon),
        login: b.clone(),
        release,
        _dir: fifo._dir,
    };
    w.ctx.daemon = Arc::downgrade(&probe.daemon);
    w.login = Some(b.clone());

    let mut refusal: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../atm-claude-adapter/tests/fixtures/claude-weekly-overage-exhausted.json"
    ))
    .unwrap();
    let reset = now_ms() / 1000 + 86_400;
    refusal["resetsAt"] = json!(reset);
    let assistant = json!({"type":"assistant", "session_id":"s1", "is_api_error_message":true,
        "api_error":"usage_limit_reached", "api_error_params":{"rate_limit_info":refusal}});
    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    let init = r#"{"type":"system","subtype":"init","session_id":"s1","model":"claude-fable-5-2"}"#;
    let result = r#"{"type":"result","session_id":"s1","subtype":"success","is_error":true,"api_error":"usage_limit_reached"}"#;
    writeln!(out, "{init}\n{assistant}\n{result}").unwrap();
    w.read_output(false).unwrap();
    assert!(load(&w.path).unwrap().unwrap().parked.is_some());
    assert!(w.parked_tick().unwrap());
    (probe, b, a, reset * 1000)
}

#[test]
fn weekly_overage_refusal_leaves_other_models_on_the_login_when_fable_is_full() {
    use serde_json::{json, Value};
    let mut usage: Value = serde_json::from_str(include_str!(
        "../../../../atm-claude-adapter/tests/fixtures/claude-usage.json"
    ))
    .unwrap();
    let limits = usage["response"]["response"]["rate_limits"]["limits"]
        .as_array_mut()
        .unwrap();
    let day = 86_400;
    let now = i64::try_from(now_ms() / 1000).unwrap();
    let fable_reset = jiff::Timestamp::from_second(now + day / 4).unwrap();
    let all_reset = jiff::Timestamp::from_second(now + day).unwrap();
    for (window, (percent, reset)) in limits.iter_mut().zip([(60, all_reset), (100, fable_reset)]) {
        window["percent"] = json!(percent);
        window["percent_precise"] = json!(percent);
        window["resets_at"] = json!(reset.to_string());
    }
    let mut prior_success = usage["response"].clone();
    prior_success["response"]["rate_limits"]["limits"][1]["percent_precise"] = json!(99.6);
    let fable_reset = u64::try_from(fable_reset.as_millisecond()).unwrap();
    for prior in [prior_success, json!({"subtype":"error"})] {
        let (probe, b, a, refusal_reset) = weekly_overage_refusal(Fifo::new(), |d, login| {
            d.usage.seed_claude(login, &prior);
            fake_claude(d, "read -r request && exec /bin/cat usage.json");
            // The wire response must be newline-terminated.
            fs::write(
                d.config().paths.run().join("usage.json"),
                format!("{usage}\n"),
            )
            .unwrap();
            None
        });
        let daemon = &probe.daemon;
        let now = now_ms();
        assert!(refusal_reset > fable_reset);
        assert_eq!(
            daemon.logins.choose([&b, &a], Some("claude-opus-4-8"), now),
            Ok(&b),
            "cached {} before the refusal",
            prior["subtype"],
        );
        assert_eq!(
            daemon.logins.choose([&b], Some("claude-fable-5-2"), now),
            Err(Some(fable_reset))
        );
        assert_eq!(
            daemon
                .logins
                .choose([&b], Some("claude-fable-5-2"), fable_reset),
            Ok(&b)
        );
    }
}

#[test]
fn weekly_overage_refusal_blocks_the_login_when_usage_is_unreadable() {
    let (probe, b, a, reset) = weekly_overage_refusal(Fifo::new(), |d, _| {
        fake_claude(d, "exit 1");
        None
    });
    let daemon = &probe.daemon;
    let now = now_ms();
    assert_eq!(
        daemon.logins.choose([&b], Some("claude-fable-5-2"), now),
        Err(Some(reset))
    );
    assert_eq!(
        daemon.logins.choose([&b, &a], Some("claude-opus-4-8"), now),
        Ok(&a)
    );
}

#[test]
fn weekly_overage_refusal_falls_back_when_the_uncached_probe_hangs() {
    let fifo = Fifo::new();
    let run = fifo.paths.run();
    fs::create_dir_all(&run).unwrap();
    let hang = run.join("hang");
    assert!(Command::new("mkfifo")
        .arg(&hang)
        .status()
        .unwrap()
        .success());
    let mut release = OpenOptions::new()
        .read(true)
        .write(true)
        .open(hang)
        .unwrap();
    let worker_release = release.try_clone().unwrap();
    let (running, finished) = mpsc::channel::<()>();
    let worker = thread::spawn(move || {
        // Drop this sender last, even on unwind, so the watchdog includes fixture cleanup.
        let _running = running;
        let (probe, b, a, reset) = weekly_overage_refusal(fifo, |d, _| {
            fake_claude(
                d,
                "read -r request && printf '{' && echo started >> started && read -r unused < hang",
            );
            Some(worker_release)
        });
        let daemon = &probe.daemon;
        let now = now_ms();
        assert_eq!(
            daemon.logins.choose([&b], Some("claude-fable-5-2"), now),
            Err(Some(reset))
        );
        assert_eq!(
            daemon.logins.choose([&b, &a], Some("claude-opus-4-8"), now),
            Ok(&a)
        );
        // The fallback ran while the fixture was still holding the FIFO, with just one probe.
        assert_eq!(
            fs::read_to_string(daemon.config().paths.run().join("started")).unwrap(),
            "started\n"
        );
    });
    if finished.recv_timeout(Duration::from_mins(2)) == Err(mpsc::RecvTimeoutError::Timeout) {
        // Cleanup itself can be stuck. Release the fake from here and fail without joining.
        let _ = release.write_all(b"\n");
        panic!("hung waiting for usage fallback or probe cleanup");
    }
    worker.join().unwrap();
}

#[test]
fn a_large_stopped_queue_fits_in_history_lines() {
    use atm_core::limits::MAX_LINE;
    use atm_protocol::{Body, HistoryLine, Response};

    let fifo = Fifo::new();
    let mut w = fifo.worker(true);
    const PENDING: u64 = 70_000;
    let mut message = w
        .ctx
        .store
        .append(Draft {
            from: Address::Person("fixture".into()),
            to: w.me.clone(),
            body: "queued".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            firing: None,
            sent_at: None,
        })
        .unwrap();
    // Seed the remaining private log through a buffer instead of syncing every simulated send.
    let mut log = io::BufWriter::new(
        OpenOptions::new()
            .append(true)
            .open(fifo.paths.log())
            .unwrap(),
    );
    for n in 2..=PENDING {
        message.id = MessageId::new(n).unwrap();
        message.blocker = n == 2;
        message.fyi = n > 2;
        serde_json::to_writer(&mut log, &message).unwrap();
        writeln!(log).unwrap();
    }
    log.into_inner().unwrap();
    w.ctx.store = Arc::new(Store::open(&fifo.paths.root).unwrap());

    gone(&w.ctx, &fifo.record.id, None, true);

    let notices = w.ctx.store.after(PENDING);
    let mut answered = Vec::new();
    for notice in &notices {
        let line = Response {
            id: "1".into(),
            body: Body::Result(serde_json::to_value(HistoryLine::Message(notice.clone())).unwrap()),
        };
        let len = serde_json::to_vec(&line).unwrap().len() + 1;
        assert!(len <= MAX_LINE, "stop notice needs {len} bytes on the wire");
        assert!(notice.notice);
        assert_eq!(notice.to, message.from);
        answered.extend(notice.answer_ids().map(|id| id.number()));
    }
    assert!(notices.len() > 1);
    assert_eq!(
        notices[0].reply_to,
        MessageId::new(2),
        "anchor on the blocker"
    );
    answered.sort_unstable();
    assert!(
        answered.into_iter().eq(1..=PENDING),
        "settle every pending ID once"
    );
}

#[test]
fn an_open_turn_is_recorded_as_stopped_only_if_the_run_is_gone() {
    for end_turn in [false, true] {
        let fifo = Fifo::new();
        let mut w = fifo.worker(true);
        fs::write(&fifo.record.output, "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"unfinished\"}]}}\n").unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(Note::Halt { end_turn }).unwrap();
        w.run(rx, false).unwrap();
        let path = fifo.paths.root.join("turns.jsonl");
        assert_eq!(path.exists(), end_turn);
        if end_turn {
            let row: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(row["how"], "stopped");
            assert!(row.get("cost").is_none());
        }
    }
}

#[test]
fn a_frame_that_left_the_pipe_is_no_longer_editable_even_before_a_taken_receipt() {
    let mut fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    let original = offer(&mut worker, "old text", false);
    assert!(worker.edit_marker(original).unwrap().is_some());
    worker.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("old text"));
    assert!(worker.state.tracker.untaken().contains(&original));
    assert_eq!(
        worker.edit_marker(original).unwrap_err().code,
        code::ALREADY_TAKEN
    );
}

#[test]
fn a_committed_edit_rewinds_the_saved_frames_before_recovery_can_write_them() {
    let mut fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    worker.state.tracker.begin_own();
    let original = offer_blocker(&mut worker, "withdrawn body");
    let later = offer_blocker(&mut worker, "later body");
    assert_eq!(worker.state.pipe.pending.len(), 2);
    assert!(worker.edit_marker(original).unwrap().is_some());
    worker.checkpoint().unwrap();
    let replacement = worker
        .ctx
        .store
        .append_edit(original, "replacement body".into(), None)
        .unwrap();
    assert!(replacement.id > later);
    drop(worker); // The log commit won, the tracker's old checkpoint did not move.

    let mut recovered = fifo.worker(false);
    let (_tx, rx) = mpsc::channel();
    assert!(recovered.recover(&rx).unwrap().is_none());
    assert!(
        fifo.read_pipe().is_empty(),
        "recovery must not write stale frames"
    );
    let facts = Inbox {
        ctx: &recovered.ctx,
        me: &recovered.me,
    };
    let actions = recovered.state.tracker.due(now_ms(), 5000, &facts);
    recovered.actions(actions).unwrap();
    recovered.write_pending().unwrap();
    let delivered = fifo.read_pipe();
    assert!(!delivered.contains("withdrawn body"), "{delivered}");
    assert!(
        delivered.find("replacement body").unwrap() < delivered.find("later body").unwrap(),
        "{delivered}"
    );
}

#[test]
fn a_reply_does_not_stand_for_an_owed_notice() {
    let fifo = Fifo::new();
    let w = fifo.worker(true);
    let seat = w.me.clone();
    let person = Address::Person("sender".into());
    let draft = |body: &str, notice: bool| Draft {
        firing: None,
        sent_at: None,
        from: seat.clone(),
        to: person.clone(),
        body: body.into(),
        reply_to: Some("m1".parse().unwrap()),
        blocker: false,
        fyi: false,
        notice,
        final_text: false,
    };
    let after = w.ctx.store.last_number();
    // The seat's own reply to the firing, in mid-turn.
    w.ctx.store.append(draft("progress", false)).unwrap();
    let notice = FiringNotice {
        to: person.clone(),
        reply_to: Some("m1".parse().unwrap()),
        body: "s1 failed after 3 tries (boom)".into(),
    };
    tell_owed(&w.ctx, &seat, notice).unwrap();
    let notices: Vec<_> = w
        .ctx
        .store
        .after(after)
        .into_iter()
        .filter(|m| m.notice)
        .map(|m| m.body)
        .collect();
    assert_eq!(notices, ["s1 failed after 3 tries (boom)"]);
}

fn recover(w: &mut Worker) {
    let (_sender, rx) = mpsc::channel();
    assert!(w.recover(&rx).unwrap().is_none());
    w.write_pending().unwrap();
}

// Captured: agy 1.5.22, 2026-12-02. Fields not read by the dialect are omitted.
#[cfg(feature = "agy")]
const AGY_INPUT_0: &str = r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#;
#[cfg(feature = "agy")]
const AGY_INPUT_2: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"user_input"}}"#;
#[cfg(feature = "agy")]
const AGY_INPUT_4: &str = r#"{"event":"step_update","step_update":{"step_index":4,"state":"DONE","step_type":"user_input"}}"#;
#[cfg(feature = "agy")]
const AGY_FIRST: &str = concat!(
    r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","text_delta":"FIRST-A\n"}}"#,
    "\n",
    r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-A\n"}}"#,
);
#[cfg(feature = "agy")]
const AGY_SECOND: &str = concat!(
    r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"FIRST-B\n"}}"#,
    "\n",
    r#"{"event":"result","result":{"status":"SUCCESS","response":"FIRST-B\n"}}"#,
);
#[cfg(feature = "agy")]
const AGY_THIRD: &str = concat!(
    r#"{"event":"step_update","step_update":{"step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"SECOND-TOOL\n"}}"#,
    "\n",
    r#"{"event":"result","result":{"status":"SUCCESS","response":"SECOND-TOOL\n"}}"#,
);

// Captured: agy 1.5.28, 2026-12-10. Fields not read by the dialect are omitted.
#[cfg(feature = "agy")]
const AGY_TOOL_ACTIVE: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls"}}}}"#;
#[cfg(feature = "agy")]
const AGY_TOOL_DONE: &str = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"ls"},"output":"Command exited with code 0.\n\nCommand output:\nhello.txt  other.txt\r\n"}}}"#;
#[cfg(feature = "agy")]
const AGY_TOOL_TEXT: &str = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"Two files.\n"}}"#;

/// Each step the trace shows: its number, its turn and what it is.
#[cfg(feature = "agy")]
fn trace_steps(w: &Worker) -> Vec<(u64, u64, StepKind)> {
    let lines = w.trace.lock().trace.lines(0, usize::MAX, 100);
    lines
        .into_iter()
        .filter_map(|line| match line {
            atm_protocol::TraceLine::Step(step) => Some((step.n, step.turn, step.kind)),
            _ => None,
        })
        .collect()
}

/// agy's dialect as it was before it reported steps: it yields none, and saves three values.
#[cfg(feature = "agy")]
struct AgyBeforeSteps(atm_agy_adapter::Agy);

#[cfg(feature = "agy")]
impl Dialect for AgyBeforeSteps {
    fn ack_mode(&mut self) -> atm_core::harness::AckMode<'_> {
        self.0.ack_mode()
    }
    fn line(&self, marker: &str, text: &str, busy: bool) -> String {
        self.0.line(marker, text, busy)
    }
    fn read(&mut self, line: &str) -> Vec<Event> {
        let mut events = self.0.read(line);
        events.retain(|event| !matches!(event, Event::Step(_)));
        events
    }
    fn save(&self) -> serde_json::Value {
        let mut saved = self.0.save();
        saved.as_array_mut().unwrap().truncate(3);
        saved
    }
    fn restore(&mut self, saved: &serde_json::Value) {
        self.0.restore(saved);
    }
    fn write_policy(&self) -> WritePolicy {
        self.0.write_policy()
    }
}

#[cfg(feature = "agy")]
#[test]
fn agy_seat_first_read_by_an_older_atmd_shows_only_the_steps_read_since() {
    let mut fifo = Fifo::new();
    fifo.record.harness = "agy".into();
    let later = |line: &str, from: u64, to: u64| {
        line.replace(
            &format!(r#""step_index":{from}"#),
            &format!(r#""step_index":{to}"#),
        )
    };
    // The older atmd reads a whole turn with a tool, then the next turn up to its tool's start.
    let mut w = fifo.worker_with(Box::new(AgyBeforeSteps(Default::default())), true);
    offer_blocker(&mut w, "first");
    w.write_pending().unwrap();
    let answer = r#"{"event":"result","result":{"status":"SUCCESS","response":"Two files.\n"}}"#;
    fifo.agy_output(
        &mut w,
        &format!("{AGY_INPUT_0}\n{AGY_TOOL_ACTIVE}\n{AGY_TOOL_DONE}\n{AGY_TOOL_TEXT}\n{answer}"),
    );
    assert!(!w.state.tracker.open());
    offer_blocker(&mut w, "second");
    w.write_pending().unwrap();
    fifo.agy_output(
        &mut w,
        &format!("{AGY_INPUT_4}\n{}", later(AGY_TOOL_ACTIVE, 2, 5)),
    );
    assert!(w.state.tracker.open());
    assert_eq!(trace_steps(&w), []);
    w.checkpoint().unwrap();
    drop(w);

    // This atmd takes over: the first turn's steps are not the second turn's.
    let mut w = fifo.agy(false);
    w.rebuild().unwrap();
    assert_eq!(trace_steps(&w), []);
    fifo.agy_output(
        &mut w,
        &format!(
            "{}\n{}",
            later(AGY_TOOL_DONE, 2, 5),
            later(AGY_TOOL_TEXT, 3, 6)
        ),
    );
    // The tool began before the steps were counted, so its result names no call.
    let since = [
        (
            1,
            2,
            StepKind::ToolResult {
                call: None,
                ok: true,
                size: 67,
            },
        ),
        (
            2,
            2,
            StepKind::Text {
                text: "Two files.\n".into(),
            },
        ),
    ];
    assert_eq!(trace_steps(&w), since);
    w.checkpoint().unwrap();
    drop(w);

    // And it stays so across its own restarts.
    let mut w = fifo.agy(false);
    w.rebuild().unwrap();
    assert_eq!(trace_steps(&w), since);
    fifo.agy_output(
        &mut w,
        &format!(
            "{}\n{}",
            later(AGY_TOOL_ACTIVE, 2, 7),
            later(AGY_TOOL_DONE, 2, 7)
        ),
    );
    let steps = trace_steps(&w);
    assert_eq!(steps.len(), 4);
    assert_eq!(
        steps[3],
        (
            4,
            2,
            StepKind::ToolResult {
                call: Some(3),
                ok: true,
                size: 67
            }
        )
    );
}

#[cfg(feature = "agy")]
#[test]
fn agy_steps_show_while_the_turn_runs_and_after_a_restart() {
    let mut fifo = Fifo::new();
    fifo.record.harness = "agy".into();
    let steps = |w: &Worker| -> Vec<_> {
        let steps = trace_steps(w).into_iter();
        steps.map(|(n, _, kind)| (n, kind)).collect()
    };
    let call = StepKind::ToolCall {
        tool: "run_command".into(),
        label: "ls".into(),
    };
    let mut w = fifo.agy(true);
    offer_blocker(&mut w, "list the folder");
    w.write_pending().unwrap();
    fifo.agy_output(&mut w, &format!("{AGY_INPUT_0}\n{AGY_TOOL_ACTIVE}"));
    assert_eq!(steps(&w), [(1, call.clone())]);
    w.checkpoint().unwrap();
    drop(w);

    // The trace is rebuilt from the output; the restored dialect goes on counting from the same number.
    let mut w = fifo.agy(false);
    w.rebuild().unwrap();
    fifo.agy_output(&mut w, &format!("{AGY_TOOL_DONE}\n{AGY_TOOL_TEXT}"));
    let result = StepKind::ToolResult {
        call: Some(1),
        ok: true,
        size: 67,
    };
    let text = StepKind::Text {
        text: "Two files.\n".into(),
    };
    assert_eq!(steps(&w), [(1, call), (2, result), (3, text)]);
    assert!(w.state.tracker.open());
}

#[cfg(feature = "agy")]
#[test]
fn agy_restart_never_rewrites_a_confirmed_whole_write() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    let first = offer_blocker(&mut w, "first prompt");
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("first prompt"));
    drop(w);
    let mut w = fifo.agy(false);
    recover(&mut w);
    assert_eq!(fifo.read_pipe(), "");
    fifo.agy_output(&mut w, AGY_INPUT_0);
    let second = offer_blocker(&mut w, "second prompt");
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("second prompt"));
    fifo.agy_output(&mut w, &format!("{AGY_FIRST}\n{AGY_INPUT_2}\n{AGY_SECOND}"));
    let replies: Vec<_> = w
        .ctx
        .store
        .after(2)
        .into_iter()
        .map(|m| (m.reply_to.unwrap(), m.body))
        .collect();
    assert_eq!(
        replies,
        [(first, "FIRST-A\n".into()), (second, "FIRST-B\n".into())]
    );
}

#[test]
fn usage_limit_ends_a_turn_as_an_error_without_rollover() {
    let fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    let id = offer_blocker(&mut worker, "hello");
    let marker = worker.state.pipe.pending[0].marker.clone();
    worker.track_event(Event::Taken { marker }).unwrap();
    worker
        .track_event(Event::UsageLimit {
            scope: UsageScope::Login,
            reset_at_ms: None,
        })
        .unwrap();
    assert!(!worker.state.tracker.open());
    assert!(matches!(
        worker.trace.lock().trace.ended(1),
        Some(Ended::Error { .. })
    ));
    let replies = worker.ctx.store.after(id.number());
    assert_eq!(replies.len(), 1);
    assert!(replies[0].notice);
    assert_eq!(replies[0].reply_to, Some(id));
}

#[test]
fn restart_recovers_a_trace_only_turn_and_ends_it_on_answer() {
    let fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    worker.trace.begin(None, None, None).unwrap();
    // A legacy checkpoint counted this journal mark but had no tracker turn.
    assert!(!worker.state.tracker.open());
    worker.checkpoint().unwrap();
    drop(worker);
    let mut resumed = fifo.worker(false);
    resumed.rebuild().unwrap();
    assert!(resumed.state.tracker.open());
    resumed
        .track_event(Event::Answered {
            text: "finished".into(),
            error: None,
        })
        .unwrap();
    assert!(!resumed.state.tracker.open());
    assert_eq!(resumed.trace.lock().trace.ended(1), Some(&Ended::Answered));
}

#[test]
fn pending_firing_is_visible_after_restart_and_clears_on_refusal() {
    let fifo = Fifo::new();
    let mut worker = fifo.worker(true);
    let message = worker
        .ctx
        .store
        .append(Draft {
            sent_at: None,
            from: Address::Person("owner".into()),
            to: worker.me.clone(),
            body: "scheduled".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            firing: Some(atm_core::message::Firing {
                schedule: "s1".parse().unwrap(),
                for_: Address::Person("owner".into()),
                due: 0,
                attempt: 1,
                check: None,
            }),
        })
        .unwrap();
    worker.state.tracker.offer_firing(&message);
    let facts = Inbox {
        ctx: &worker.ctx,
        me: &worker.me,
    };
    let actions = worker.state.tracker.due(message.at, 5_000, &facts);
    worker.actions(actions).unwrap();
    let marker = worker.state.pipe.pending[0].marker.clone();
    assert_eq!(worker.trace.lock().firing, Some(message.id));
    worker.checkpoint().unwrap();
    drop(worker);
    let mut resumed = fifo.worker(false);
    resumed.rebuild().unwrap();
    assert_eq!(resumed.trace.lock().firing, Some(message.id));
    resumed
        .track_event(Event::Refused {
            marker,
            why: "input refused".into(),
        })
        .unwrap();
    assert_eq!(resumed.trace.lock().firing, None);
}

#[cfg(feature = "agy")]
#[test]
fn old_delivery_snapshot_resumes_pending_agy_input_and_upgrades_on_save() {
    let fifo = Fifo::new();
    let mut worker = fifo.agy(true);
    let first = offer_blocker(&mut worker, "first prompt");
    let marker = worker.state.pipe.pending[0].marker.clone();
    worker.write_pending().unwrap();
    let path = worker.path.clone();
    drop(worker);

    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // Old delivery.json encoded agy's tuple as JSON text inside a JSON string.
    saved["dialect"] =
        serde_json::Value::String(serde_json::json!([[marker], null, null]).to_string());
    fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();

    let mut resumed = fifo.agy(false);
    recover(&mut resumed);
    fifo.agy_output(&mut resumed, &format!("{AGY_INPUT_0}\n{AGY_FIRST}"));
    let replies = resumed.ctx.store.after(first.number());
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].reply_to, Some(first));
    resumed.checkpoint().unwrap();
    let upgraded: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert!(upgraded["dialect"].is_array());
}

#[cfg(feature = "agy")]
#[test]
fn agy_uncertain_write_is_not_replayed_and_holds_later_lines() {
    for was_written in [false, true] {
        let mut fifo = Fifo::new();
        let mut w = fifo.agy(true);
        offer_blocker(&mut w, "first prompt");
        w.write_pending().unwrap();
        assert!(fifo.read_pipe().contains("first prompt"));
        fifo.agy_output(&mut w, AGY_INPUT_0);
        let second = offer_blocker(&mut w, "uncertain prompt");
        let uncertain = w.state.pipe.pending.front_mut().unwrap();
        uncertain.uncertain = true;
        let line = uncertain.line.clone();
        w.checkpoint().unwrap();
        if was_written {
            assert_eq!(
                w.state
                    .pipe
                    .fd
                    .as_mut()
                    .unwrap()
                    .write(line.as_bytes())
                    .unwrap(),
                line.len()
            );
            assert_eq!(fifo.read_pipe(), line);
        }
        drop(w);
        let mut w = fifo.agy(false);
        recover(&mut w);
        assert_eq!(fifo.read_pipe(), "");
        let third = offer_blocker(&mut w, "later prompt");
        w.write_pending().unwrap();
        assert_eq!(fifo.read_pipe(), "");
        fifo.agy_output(&mut w, AGY_FIRST);
        w.write_pending().unwrap();
        assert_eq!(fifo.read_pipe(), "");
        if was_written {
            fifo.agy_output(&mut w, AGY_INPUT_2);
            w.write_pending().unwrap();
            assert!(fifo.read_pipe().contains("later prompt"));
            fifo.agy_output(&mut w, &format!("{AGY_SECOND}\n{AGY_INPUT_4}\n{AGY_THIRD}"));
            let replies = w.ctx.store.after(4);
            assert_eq!(replies[0].reply_to.as_ref(), Some(&second));
            assert_eq!(replies[1].reply_to.as_ref(), Some(&third));
        }
    }
}

fn deny_growth(_: &File, _: usize) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::EPERM))
}

fn simulate_growth(fifo: &Fifo, pipe: &mut PipeWriter) -> usize {
    // Reserve real room, but simulate a smaller initial capacity. If the kernel cannot grant
    // 256 KiB, the exercise scales down to the capacity already granted on open.
    let _ = launcher::set_pipe_size(&fifo.reader, 2 * DEFAULT_CAPACITY);
    let granted = launcher::pipe_size(&fifo.reader).unwrap();
    pipe.capacity = granted / 2;
    pipe.resize = Some(|fd, target| {
        assert_eq!(target, launcher::pipe_size(fd).unwrap());
        Ok(())
    });
    granted
}

#[cfg(feature = "agy")]
#[test]
fn agy_grows_the_pipe_for_a_restored_line_and_delivers_it_in_one_write() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    let grown = simulate_growth(&fifo, &mut w.state.pipe);
    let initial = w.state.pipe.capacity;
    let body = "x".repeat(initial);
    offer_blocker(&mut w, &body);
    let frame = w.state.pipe.pending[0].line.clone();
    assert!(frame.len() > initial && frame.len() <= grown);
    w.checkpoint().unwrap();
    // Restore the saved frames while retaining our private FIFO, so the test does not need
    // to release the reserved pages and ask the kernel for them a second time.
    let saved = load(&w.path).unwrap().unwrap();
    w.state.pipe.pending = saved.pipe.pending;
    // Occupied pipe (e.g. unread input from before restart): even after growth the large
    // frame waits for empty, so nothing can read only a fragment of this frame.
    w.state.pipe.fd.as_mut().unwrap().write_all(b"x").unwrap();
    w.write_pending().unwrap();
    assert_eq!(w.state.pipe.capacity, grown);
    assert_eq!(launcher::pipe_unread(&fifo.reader).unwrap(), 1);
    assert_eq!(w.state.pipe.pending[0].written, 0);
    assert_eq!(fifo.read_pipe(), "x");
    w.write_pending().unwrap();
    assert_eq!(fifo.read_pipe(), frame);
    assert!(w.state.pipe.is_empty());
}

#[test]
fn claude_prefers_a_whole_frame_when_the_pipe_can_grow() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let grown = simulate_growth(&fifo, &mut w.state.pipe);
    let initial = w.state.pipe.capacity;
    offer_blocker(&mut w, &"x".repeat(initial));
    let frame = w.state.pipe.pending[0].line.clone();
    assert!(frame.len() > initial && frame.len() <= grown);
    w.write_pending().unwrap();
    assert_eq!(w.state.pipe.capacity, grown);
    assert_eq!(fifo.read_pipe(), frame);
    assert!(w.state.pipe.is_empty());
}

#[cfg(feature = "agy")]
#[test]
fn agy_reports_denied_growth_once_without_poisoning_the_next_marker() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    w.state.pipe.resize = Some(deny_growth);
    let too_long = "x".repeat(w.state.pipe.capacity);
    let oversized = offer_blocker(&mut w, &too_long);
    w.write_pending().unwrap();
    assert_eq!(fifo.read_pipe(), "");
    assert!(w.state.pipe.is_empty());
    assert!(w.state.tracker.untaken().is_empty());

    w.dispatch(now_ms()).unwrap();
    w.write_pending().unwrap();
    let replies = w.ctx.store.after(oversized.number());
    assert_eq!(replies.len(), 1);
    let skipped = &replies[0];
    assert_eq!(skipped.reply_to, Some(oversized));
    assert_eq!(skipped.to, Address::Person("sender".into()));
    assert!(skipped.notice);
    assert!(skipped.body.contains("per-user pipe budget is full"));
    assert!(skipped.body.contains("fewer seats"));
    assert!(skipped.body.contains("fs.pipe-user-pages-soft"));

    let next = offer_blocker(&mut w, "fits in the pipe");
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("fits in the pipe"));
    fifo.agy_output(&mut w, &format!("{AGY_INPUT_0}\n{AGY_FIRST}"));
    let reply = w.ctx.store.after(next.number()).pop().unwrap();
    assert_eq!(reply.reply_to, Some(next));
    assert_eq!(reply.body, "FIRST-A\n");
}

#[test]
fn an_fyi_stays_editable_when_its_starter_cannot_be_framed() {
    let fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let fyi = offer_message(&mut w, "waiting context", false, true);
    // Pictures that have disappeared before dispatch make the starter fail locally, before any write.
    let src = fifo.paths.root.join("fixture.png");
    fs::write(&src, b"\x89PNG\r\n\x1a\n").unwrap();
    let body = "[Image #1]";
    let images = crate::images::read(
        body,
        &[atm_protocol::SendImage {
            number: 1,
            path: src.to_string_lossy().into_owned(),
        }],
        Default::default(),
    )
    .unwrap();
    let starter = w
        .ctx
        .store
        .append_attachments(
            Draft {
                from: Address::Person("sender".into()),
                to: w.me.clone(),
                body: body.into(),
                reply_to: None,
                blocker: false,
                fyi: false,
                notice: false,
                final_text: false,
                firing: None,
                sent_at: None,
            },
            &images,
            None,
            None,
        )
        .unwrap();
    let saved = fifo
        .paths
        .message_images()
        .join(format!("{}-1.png", starter.id));
    fs::create_dir(fifo.paths.image_inbox(&w.record.id)).unwrap();
    fs::remove_file(saved).unwrap();
    w.state.tracker.offer(&starter);
    w.dispatch(now_ms()).unwrap();
    assert!(w.state.pipe.is_empty());
    assert_eq!(w.edit_marker(fyi).unwrap(), None);
}

#[test]
fn a_vanished_fyi_picture_does_not_sink_the_waking_message() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let src = fifo.paths.root.join("fixture.png");
    fs::write(&src, b"\x89PNG\r\n\x1a\n").unwrap();
    let body = "FYI context [Image #1]";
    let images = crate::images::read(
        body,
        &[atm_protocol::SendImage {
            number: 1,
            path: src.to_string_lossy().into_owned(),
        }],
        Default::default(),
    )
    .unwrap();
    let fyi = w
        .ctx
        .store
        .append_attachments(
            Draft {
                from: Address::Person("sender".into()),
                to: w.me.clone(),
                body: body.into(),
                reply_to: None,
                blocker: false,
                fyi: true,
                notice: false,
                final_text: false,
                firing: None,
                sent_at: None,
            },
            &images,
            None,
            None,
        )
        .unwrap();
    let saved = fifo
        .paths
        .message_images()
        .join(format!("{}-1.png", fyi.id));
    fs::create_dir(fifo.paths.image_inbox(&w.record.id)).unwrap();
    fs::remove_file(saved).unwrap();

    w.state.tracker.offer(&fyi);
    w.dispatch(now_ms()).unwrap();
    assert!(w.state.tracker.idle());
    assert!(w.state.pipe.is_empty());

    let wake = offer(&mut w, "please answer", false);
    w.write_pending().unwrap();
    let line = fifo.read_pipe();
    let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
    let marker = frame["uuid"].as_str().unwrap();
    let content = frame["message"]["content"].as_str().unwrap();
    assert!(content.contains(body), "{content}");
    assert!(
        content.contains("\n> [FYI pictures unavailable]"),
        "{content}"
    );
    assert!(content.contains("please answer"), "{content}");
    assert!(!content.contains("[Image #1:"), "{content}");

    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    writeln!(
        out,
        "{}\n{}\n{}",
        serde_json::json!({"type":"command_lifecycle","command_uuid":marker,"state":"queued"}),
        serde_json::json!({"type":"command_lifecycle","command_uuid":marker,"state":"started"}),
        serde_json::json!({"type":"result","subtype":"success","is_error":false,"result":"done"})
    )
    .unwrap();
    w.read_output(false).unwrap();
    assert!(w.state.tracker.idle());
    assert!(w.state.tracker.untaken().is_empty());
    let replies = w.ctx.store.after(wake.number());
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].reply_to, Some(wake));
    assert!(!replies[0].notice);
    assert_eq!(replies[0].body, "done");
}

#[cfg(feature = "agy")]
#[test]
fn agy_keeps_fyis_for_the_next_turn_when_the_first_batch_cannot_grow() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    launcher::set_pipe_size(&fifo.reader, launcher::page_size()).unwrap();
    let capacity = launcher::pipe_size(&fifo.reader).unwrap();
    w.state.pipe.capacity = capacity;
    w.state.pipe.resize = Some(deny_growth);
    let context_a = "a".repeat(capacity / 4);
    let context_b = "b".repeat(capacity / 4);
    let fyi_a = offer_message(&mut w, &context_a, false, true);
    let fyi_b = offer_message(&mut w, &context_b, false, true);
    assert!(w.state.tracker.idle());

    // The starter fits alone, but adding both FYIs would need a resize that is denied.
    let starter = "x".repeat(capacity / 2);
    let wake = offer_blocker(&mut w, &starter);
    w.write_pending().unwrap();
    let line = fifo.read_pipe();
    assert!(line.contains(&starter));
    assert!(!line.contains(&context_a) && !line.contains(&context_b));
    fifo.agy_output(&mut w, &format!("{AGY_INPUT_0}\n{AGY_FIRST}"));
    assert_eq!(w.state.tracker.untaken(), [fyi_a, fyi_b]);
    let first_reply = w.ctx.store.after(wake.number()).pop().unwrap();
    assert_eq!(first_reply.reply_to, Some(wake));
    assert!(!first_reply.notice);

    // Still no extra pipe budget, but both FYIs fit alongside this shorter wake.
    let next = offer_blocker(&mut w, "wake with context");
    w.write_pending().unwrap();
    let line = fifo.read_pipe();
    assert!(line.contains(&context_a) && line.contains(&context_b));
    assert!(line.contains("wake with context"));
    fifo.agy_output(&mut w, &format!("{AGY_INPUT_2}\n{AGY_SECOND}"));
    assert!(w.state.tracker.untaken().is_empty());
    let second_reply = w.ctx.store.after(next.number()).pop().unwrap();
    assert_eq!(second_reply.reply_to, Some(next));
    assert!(!second_reply.notice);
}

#[test]
fn an_incomplete_output_line_keeps_its_offset_until_the_newline() {
    let fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    out.write_all(b"complete\npart").unwrap();
    w.read_output(false).unwrap();
    w.checkpoint().unwrap();
    assert_eq!(load(&w.path).unwrap().unwrap().offset, 9);
    out.write_all(b"ial\n").unwrap();
    w.read_output(false).unwrap();
    assert_eq!(w.state.offset, 17);
}

#[test]
fn a_small_line_waits_intact_for_space() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let filler = [b'x'; PIPE_BUF];
    while w.state.pipe.fd.as_mut().unwrap().write(&filler).is_ok() {}
    let line = "a".repeat(PIPE_BUF - 1) + "\n";
    w.state
        .pipe
        .pending
        .push_back(Pending::new("marker".into(), line.clone()));
    w.write_pending().unwrap();
    let mut out = Vec::new();
    fifo.drain(&mut out);
    assert!(!out.is_empty() && out.iter().all(|&byte| byte == b'x'));
    w.write_pending().unwrap();
    out.clear();
    fifo.drain(&mut out);
    assert_eq!(out, line.as_bytes());
}

#[test]
fn opening_many_fifos_does_not_reserve_the_maximum_for_each() {
    let fifos: Vec<_> = (0..16).map(|_| Fifo::new()).collect();
    let workers: Vec<_> = fifos.iter().map(|fifo| fifo.worker(true)).collect();
    for (fifo, w) in fifos.iter().zip(workers) {
        let actual = launcher::pipe_size(&fifo.reader).unwrap();
        assert_eq!(w.state.pipe.capacity, actual);
        assert!(actual <= DEFAULT_CAPACITY);
    }
}

#[test]
fn opening_an_old_oversize_fifo_shrinks_it_without_losing_unread_data() {
    let mut fifo = Fifo::new();
    const LEGACY: usize = 1024 * 1024;
    let mut pipe = PipeWriter::default();
    let expected_actual = if launcher::set_pipe_size(&fifo.reader, LEGACY).is_ok() {
        assert_eq!(launcher::pipe_size(&fifo.reader).unwrap(), LEGACY);
        DEFAULT_CAPACITY
    } else {
        // Emulate the capacity reports if the host lacks headroom for the old 1 MiB.
        // Still shrink a real FIFO and verify that its unread bytes survive.
        let page = launcher::page_size();
        launcher::set_pipe_size(&fifo.reader, 2 * page).unwrap();
        pipe.size = Some(|fd| {
            let size = launcher::pipe_size(fd)?;
            Ok(if size == launcher::page_size() {
                DEFAULT_CAPACITY
            } else {
                LEGACY
            })
        });
        pipe.resize = Some(|fd, target| {
            assert_eq!(target, DEFAULT_CAPACITY);
            launcher::set_pipe_size(fd, launcher::page_size())
        });
        page
    };
    fifo.reader.write_all(b"unread\n").unwrap();
    pipe.open(&fifo.record.input).unwrap();
    assert_eq!(pipe.capacity, DEFAULT_CAPACITY);
    assert_eq!(launcher::pipe_size(&fifo.reader).unwrap(), expected_actual);
    assert_eq!(fifo.read_pipe(), "unread\n");
}

#[test]
fn a_line_waits_until_the_pipe_has_room_for_all_of_it() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let page = launcher::page_size();
    // The writer reserves two pages when deciding if an entire frame can fit. This case needs
    // a two-page frame, so freeing just one page would permit a partial kernel write.
    if w.state.pipe.capacity < 4 * page {
        eprintln!("test FIFO too small to exercise a frame that fits with the page margin");
        return;
    }
    let filler = vec![b'x'; page];
    while w.state.pipe.fd.as_mut().unwrap().write(&filler).is_ok() {}
    let mut freed = vec![0; page];
    fifo.reader.read_exact(&mut freed).unwrap();
    let line = "a".repeat(2 * page - 1) + "\n";
    w.state
        .pipe
        .pending
        .push_back(Pending::new("marker".into(), line.clone()));
    let unread = launcher::pipe_unread(&fifo.reader).unwrap();
    w.write_pending().unwrap();
    assert_eq!(launcher::pipe_unread(&fifo.reader).unwrap(), unread);
    assert_eq!(w.state.pipe.pending[0].written, 0);
    let mut out = Vec::new();
    fifo.drain(&mut out);
    assert!(out.iter().all(|&byte| byte == b'x'));
    w.write_pending().unwrap();
    assert!(w.state.pipe.pending.is_empty());
    out.clear();
    fifo.drain(&mut out);
    assert_eq!(out, line.as_bytes());
}

#[test]
fn a_short_legacy_uncertain_line_is_replayed_with_a_separator() {
    let mut fifo = Fifo::new();
    let line = "x".repeat(PIPE_BUF - 1) + "\n";
    let mut w = fifo.worker(true);
    let mut pending = Pending::new("marker".into(), line.clone());
    pending.uncertain = true;
    w.state.pipe.pending.push_back(pending);
    w.checkpoint().unwrap();
    let bytes = w
        .state
        .pipe
        .fd
        .as_mut()
        .unwrap()
        .write(line.as_bytes())
        .unwrap();
    assert_eq!(bytes, line.len());
    drop(w); // A kill here: the whole line went out, the saved cursor does not know.
    let mut w = fifo.worker(false);
    w.repair_pending().unwrap();
    let mut out = Vec::new();
    while !w.state.pipe.pending.is_empty() {
        w.write_pending().unwrap();
        fifo.drain(&mut out);
    }
    assert_eq!(out, format!("{line}\n{line}").as_bytes());
}

#[cfg(feature = "pi")]
#[test]
fn interrupt_withdraws_an_unsent_pi_slip_from_the_dialect_fifo() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(atm_pi_adapter::Pi::default()), true);
    offer_blocker(&mut w, "begin");
    w.write_pending().unwrap();
    fifo.read_pipe();
    let echo = r#"{"type":"message_end","message":{"role":"user"}}"#;
    fifo.agy_output(&mut w, echo);
    assert!(w.state.tracker.open());
    let slip = offer_blocker(&mut w, "withdrawn");
    let old = w.state.pipe.pending[0].marker.clone();
    let (reply, _) = mpsc::channel();
    w.interrupt(Address::Person("ada".into()), None, u64::MAX, reply);
    assert!(!w.state.pipe.contains(&old));
    assert!(w.state.tracker.untaken().contains(&slip));
    // Without a prompt receipt, pi attributes the next user echo from its own FIFO.
    assert!(
        w.dialect.read(echo).is_empty(),
        "echo matched a withdrawn slip"
    );
}

#[cfg(feature = "agy")]
#[test]
fn unsupported_interrupt_preserves_an_unsent_frame_and_its_marker() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    offer_blocker(&mut w, "begin");
    w.write_pending().unwrap();
    fifo.read_pipe();
    fifo.agy_output(&mut w, AGY_INPUT_0);
    offer_blocker(&mut w, "waiting slip");
    let marker = w.state.pipe.pending[0].marker.clone();
    let (reply, outcome) = mpsc::channel();
    w.interrupt(Address::Person("requester".into()), None, u64::MAX, reply);
    assert!(outcome.try_recv().unwrap().is_err());
    assert!(w.state.pipe.contains(&marker));
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("waiting slip"));
    assert!(w
        .dialect
        .read(AGY_INPUT_2)
        .contains(&Event::Taken { marker }));
}

#[cfg(feature = "agy")]
#[test]
fn a_paused_firing_is_withdrawn_before_the_first_byte_and_resumes_once() {
    use crate::daemon::schedule::Scheduler;
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    let who = Address::Person("sender".into());
    let m = w
        .ctx
        .store
        .append(Draft {
            sent_at: None,
            from: who.clone(),
            to: w.me.clone(),
            body: "bake".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
            firing: Some(atm_core::message::Firing {
                schedule: "s1".parse().unwrap(),
                for_: who,
                due: 1,
                attempt: 1,
                check: None,
            }),
        })
        .unwrap();
    let diary = fifo.paths.root.join("schedules.json");
    let scheduler = |paused| {
        let state = serde_json::json!({"next_id":1,"schedules":[{
            "id":"s1","seat":"x","for":"@sender","set_by":"@sender","set_at":0,"tz":"UTC",
            "when":{"once":1},"next":null,"text":"bake","paused":paused,
            "occurrence":{"due":1,"status":{"kind":"waiting","try":{"number":1,"message":m.id}}}
        }]});
        fs::write(&diary, state.to_string()).unwrap();
        Arc::new(
            Scheduler::open(
                diary.clone(),
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
            )
            .unwrap(),
        )
    };
    let due = |w: &mut Worker| {
        let facts = Inbox {
            ctx: &w.ctx,
            me: &w.me,
        };
        let actions = w.state.tracker.due(m.at, 5_000, &facts);
        w.actions(actions).unwrap();
    };
    w.ctx.firings = scheduler(false);
    w.state.tracker.offer_firing(&m);
    due(&mut w);
    let withdrawn = w.state.pipe.pending[0].marker.clone();

    // Pause after the dialect enqueues the firing and before the first FIFO write.
    w.ctx.firings = scheduler(true);
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().is_empty());
    assert!(w.state.pipe.is_empty());
    due(&mut w);

    w.ctx.firings = scheduler(false);
    w.state.tracker.offer_firing(&m);
    due(&mut w);
    let resumed = w.state.pipe.pending[0].marker.clone();
    assert_ne!(withdrawn, resumed);
    w.write_pending().unwrap();
    assert_eq!(fifo.read_pipe().lines().count(), 1);
    let events = w.dialect.read(AGY_INPUT_0);
    assert!(events.contains(&Event::Taken { marker: resumed }));
}

/// Schedules whose firings are wanted until `unwanted` is set.
#[derive(Default)]
struct Switch {
    unwanted: std::sync::atomic::AtomicBool,
    costs: Mutex<Vec<Option<f64>>>,
}

impl Firings for Switch {
    fn wanted(&self, _: &Message) -> bool {
        !self.unwanted.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn taken(&self, _: &Message) {}
    fn ended(
        &self,
        _: &Message,
        _: &str,
        _: Option<&str>,
        _: Option<&Address>,
        cost: Option<f64>,
    ) -> FiringEnd {
        self.costs.lock().unwrap().push(cost);
        FiringEnd::AsUsual
    }
    fn gone(&self, _: &str, _: bool, _: &[MessageId]) {}
    fn now(&self, _: &Message) -> Option<FiringNow> {
        None
    }
    fn lines(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

fn store_test_firing(w: &Worker) -> Message {
    w.ctx
        .store
        .append(Draft {
            sent_at: None,
            firing: Some(atm_core::message::Firing {
                schedule: "s1".parse().unwrap(),
                for_: Address::Person("sender".into()),
                due: 1,
                attempt: 1,
                check: None,
            }),
            from: Address::Person("sender".into()),
            to: w.me.clone(),
            body: "check the oven".into(),
            reply_to: None,
            blocker: false,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap()
}

/// A firing handed to `w` and formatted into its pending lines, not yet written.
fn pend_firing(w: &mut Worker) -> MessageId {
    let message = store_test_firing(w);
    w.state.tracker.offer_firing(&message);
    let facts = Inbox {
        ctx: &w.ctx,
        me: &w.me,
    };
    let actions = w.state.tracker.due(message.at, 5_000, &facts);
    w.actions(actions).unwrap();
    assert_eq!(w.state.pipe.pending.len(), 1, "formatted, not written");
    message.id
}

#[test]
fn a_firings_reported_cost_reaches_the_scheduler_and_ledger() {
    let mut fifo = Fifo::new();
    fifo.record.seat = Some("x".parse().unwrap());
    let firings = Arc::new(Switch::default());
    let mut w = fifo.worker_firings(
        Box::new(atm_claude_adapter::Claude::default()),
        true,
        firings.clone(),
    );
    let id = pend_firing(&mut w);
    let marker = w.state.pipe.pending[0].marker.clone();
    let mut out = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    writeln!(
        out,
        "{}",
        serde_json::json!({"type":"command_lifecycle","state":"started","command_uuid":marker})
    )
    .unwrap();
    writeln!(
        out,
        r#"{{"type":"result","subtype":"success","result":"all well","total_cost_usd":0.42}}"#
    )
    .unwrap();
    w.read_output(false).unwrap();
    w.checkpoint().unwrap();
    assert_eq!(*firings.costs.lock().unwrap(), [Some(0.42)]);
    let row: serde_json::Value =
        serde_json::from_slice(&fs::read(fifo.paths.root.join("turns.jsonl")).unwrap()).unwrap();
    assert_eq!(row["schedule"], "s1");
    assert_eq!(row["seat"], "x");
    assert_eq!(row["message"], id.to_string());
    assert_eq!(row["cost"], 0.42);
    assert!(
        row.get("from").is_none(),
        "the schedule, not its setter, began the turn"
    );

    // Restart atmd, not Claude. The new worker reads a turn begun by the harness and uses the old cost baseline.
    drop(w);
    let mut resumed = fifo.worker(false);
    resumed.rebuild().unwrap();
    writeln!(out, r#"{{"type":"assistant","message":{{"id":"second-call","content":[{{"type":"text","text":"a follow-up"}}]}}}}"#).unwrap();
    writeln!(
        out,
        r#"{{"type":"result","subtype":"success","result":"a follow-up","total_cost_usd":0.54}}"#
    )
    .unwrap();
    resumed.read_output(false).unwrap();
    resumed.checkpoint().unwrap();
    let ledger = fs::read_to_string(fifo.paths.root.join("turns.jsonl")).unwrap();
    let rows: Vec<serde_json::Value> = ledger
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], row);
    assert!(rows[1].get("message").is_none());
    assert!(rows[1].get("schedule").is_none());
    assert!((rows[1]["cost"].as_f64().unwrap() - 0.12).abs() < 1e-12);
}

#[test]
fn a_firing_its_schedule_no_longer_wants_is_not_written_even_once_formatted() {
    use std::sync::atomic::Ordering;
    let claude = || Box::new(atm_claude_adapter::Claude::default());
    // Paused after its line was formatted, before any of it was written (as one waiting for room is).
    let mut fifo = Fifo::new();
    let switch = Arc::new(Switch::default());
    let mut w = fifo.worker_firings(claude(), true, switch.clone());
    let fyi = offer_message(&mut w, "waiting context", false, true);
    let id = pend_firing(&mut w);
    assert!(w.state.pipe.pending[0].line.contains("waiting context"));
    switch.unwanted.store(true, Ordering::SeqCst);
    w.write_pending().unwrap();
    assert_eq!(fifo.read_pipe(), "");
    assert!(w.state.pipe.is_empty());
    // Given back to the tracker, which lets it go at its next look.
    let facts = Inbox {
        ctx: &w.ctx,
        me: &w.me,
    };
    assert!(w.state.tracker.due(u64::MAX / 2, 5_000, &facts).is_empty());
    assert_eq!(w.state.tracker.untaken(), [fyi]);
    assert!(!w.state.tracker.untaken().contains(&id));
    assert_eq!(
        w.edit_marker(fyi).unwrap(),
        None,
        "the whole FYI was returned unsent"
    );

    // Still wanted: it goes out.
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_firings(claude(), true, Arc::new(Switch::default()));
    pend_firing(&mut w);
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("check the oven"));
}

#[test]
fn a_firing_no_longer_wanted_waiting_for_room_is_taken_back_before_there_is_any() {
    use std::sync::atomic::Ordering;
    let mut fifo = Fifo::new();
    let switch = Arc::new(Switch::default());
    let claude = Box::new(atm_claude_adapter::Claude::default());
    let mut w = fifo.worker_firings(claude, true, switch.clone());
    // The pipe is full: the firing's line waits for room.
    let fill = vec![b'x'; w.state.pipe.capacity];
    let filled = w.state.pipe.fd.as_mut().unwrap().write(&fill).unwrap();
    pend_firing(&mut w);
    w.write_pending().unwrap();
    assert_eq!(w.state.pipe.pending.len(), 1, "no room: it waits");
    switch.unwanted.store(true, Ordering::SeqCst);
    w.write_pending().unwrap();
    assert!(w.state.pipe.is_empty(), "taken back while it waited");
    let mut out = Vec::new();
    fifo.drain(&mut out);
    assert_eq!(out.len(), filled);
}

#[test]
fn a_firing_no_longer_wanted_after_a_partial_write_still_ends_its_fragment() {
    use std::sync::atomic::Ordering;
    // A firing too long to go whole: part of it is in the pipe, the write uncertain, when it is paused and atmd
    // dies before saving the cursor.
    let mut fifo = Fifo::new();
    let switch = Arc::new(Switch::default());
    let claude = || Box::new(atm_claude_adapter::Claude::default());
    let mut w = fifo.worker_firings(claude(), true, switch.clone());
    pend_firing(&mut w);
    let line = format!(
        "{{\"type\":\"user\",\"text\":\"{}\"}}\n",
        "x".repeat(w.state.pipe.capacity)
    );
    w.state.pipe.pending[0].line = line.clone();
    w.state.pipe.pending[0].uncertain = true;
    w.checkpoint().unwrap();
    let pipe = w.state.pipe.fd.as_mut().unwrap();
    let n = pipe.write(line.as_bytes()).unwrap();
    assert!(n > 0 && n < line.len());
    switch.unwanted.store(true, Ordering::SeqCst);
    drop(w);
    let mut w = fifo.worker_firings(claude(), false, switch);
    w.repair_pending().unwrap();
    let next = "{\"type\":\"user\",\"text\":\"normal message\"}\n";
    w.state
        .pipe
        .pending
        .push_back(Pending::new("next".into(), next.into()));
    let mut out = Vec::new();
    fifo.drain(&mut out);
    while !w.state.pipe.pending.is_empty() {
        w.write_pending().unwrap();
        fifo.drain(&mut out);
    }
    assert_eq!(&out[..n], &line.as_bytes()[..n]);
    assert_eq!(
        out[n],
        b'\n',
        "the next line was joined to the fragment: {:?}",
        String::from_utf8_lossy(&out[n..])
    );
    assert!(out.ends_with(next.as_bytes()));
}

#[test]
fn a_slip_not_yet_sent_waits_behind_an_interrupt() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    offer_blocker(&mut w, "first");
    let started = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("first"));
    w.track_event(Event::Taken { marker: started }).unwrap();
    // The pipe is full, say: the slip waits in the queue.
    let slip = offer_blocker(&mut w, "slip");
    assert_eq!(w.state.pipe.pending.len(), 1);
    let me = Address::Person("ada".into());
    let until = now_ms() + 60_000;
    let (reply, outcome) = mpsc::channel();
    w.interrupt(me, Some(until), u64::MAX, reply);
    let control = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    let sent = fifo.read_pipe();
    assert!(
        sent.contains("interrupt") && !sent.contains("slip"),
        "{sent}"
    );
    // It is held with the rest, and delivered once the hold is over.
    let aborted = Event::Answered {
        text: String::new(),
        error: Some(atm_core::harness::ABORTED.into()),
    };
    w.track_event(aborted).unwrap();
    // pi's order: the abort's answer after the turn it ended.
    assert!(
        outcome.try_recv().is_err(),
        "no outcome before the harness answers"
    );
    w.track_event(Event::Interrupt {
        marker: control,
        error: None,
    })
    .unwrap();
    assert_eq!(outcome.try_recv().unwrap().unwrap(), (1, 0));
    let facts = Inbox {
        ctx: &w.ctx,
        me: &w.me,
    };
    assert_eq!(w.state.tracker.due(now_ms(), 5_000, &facts), []);
    let due = w.state.tracker.due(until + 1, 5_000, &facts);
    assert!(
        matches!(due.as_slice(), [Action::Write { id, .. }] if *id == slip),
        "{due:?}"
    );
}

#[cfg(feature = "pi")]
#[test]
fn a_question_owed_at_a_restart_is_asked_once_pi_settles() {
    let fifo = Fifo::new();
    let pi = || Box::new(atm_pi_adapter::Pi::default());
    let mut w = fifo.worker_with(pi(), true);
    offer_blocker(&mut w, "first");
    let started = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    w.track_event(Event::Taken { marker: started }).unwrap();
    assert!(w.dialect.read(r#"{"type":"agent_start"}"#).is_empty());
    w.track_event(Event::Answered {
        text: "done".into(),
        error: None,
    })
    .unwrap();
    // The turn has ended and pi has not settled: atmd dies here.
    w.after_turn();
    assert!(w.state.pipe.pending.is_empty(), "not before pi settles");
    w.checkpoint().unwrap();
    drop(w);
    let mut w = fifo.worker_with(pi(), false);
    w.after_turn();
    assert!(
        w.state.pipe.pending.is_empty(),
        "still not before pi settles"
    );
    assert!(w
        .dialect
        .read(r#"{"type":"agent_settled","aborted":false}"#)
        .is_empty());
    w.after_turn();
    let asked: Vec<&str> = w
        .state
        .pipe
        .pending
        .iter()
        .map(|p| p.line.as_str())
        .collect();
    assert!(
        matches!(asked.as_slice(), [line] if line.contains("get_session_stats")),
        "{asked:?}"
    );
}

/// pi takes "first" and settles, its output missing one line, `missing`: the next plain send is still written.
#[cfg(feature = "pi")]
fn pi_missing(missing: &str) {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(atm_pi_adapter::Pi::default()), true);
    offer(&mut w, "first", false);
    let marker = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("first"));
    // Captured: pi 1.6.1, 2026-12-04: one prompt's run, ended by an abort mid-tool (fields not read left out).
    let run = [
        format!(r#"{{"id":"{marker}","type":"response","command":"prompt","success":true}}"#),
        r#"{"type":"agent_start"}"#.to_owned(),
        r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":"first"}]}}"#.to_owned(),
        r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"sleep 60"}}"#.to_owned(),
        r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"bash","result":{"content":[]},"isError":true}"#.to_owned(),
        r#"{"type":"turn_end","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"This operation was aborted"}}"#.to_owned(),
        r#"{"type":"agent_end","willRetry":false}"#.to_owned(),
        r#"{"type":"agent_settled","aborted":true}"#.to_owned(),
    ];
    let kept: Vec<&str> = run
        .iter()
        .map(String::as_str)
        .filter(|line| !line.contains(missing))
        .collect();
    assert_eq!(kept.len(), run.len() - 1, "{missing} names one line");
    fifo.agy_output(&mut w, &kept.join("\n"));
    assert!(!w.state.tracker.open(), "the turn has ended");
    offer(&mut w, "second", false);
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("second"), "missing {missing}");
}

#[cfg(feature = "pi")]
#[test]
fn pi_missing_one_event_still_takes_the_next_send() {
    for missing in [
        "agent_start",
        r#""command":"prompt""#,
        r#""role":"user""#,
        "tool_execution_start",
        "tool_execution_end",
        "turn_end",
        "agent_end",
        "agent_settled",
    ] {
        pi_missing(missing);
    }
}

#[test]
fn an_interrupt_line_not_yet_sent_when_its_request_gives_up_is_never_sent() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    offer_blocker(&mut w, "first");
    let started = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    fifo.read_pipe();
    w.track_event(Event::Taken { marker: started }).unwrap();
    // The line waits behind a full pipe, say, past the time its request gives up.
    let (reply, _) = mpsc::channel();
    w.interrupt(Address::Person("ada".into()), None, 1_000, reply);
    assert!(w.state.pipe.pending.iter().any(|p| p.control));
    w.give_up(1_000);
    assert!(w.state.pipe.pending.is_empty());
    w.write_pending().unwrap();
    assert!(!fifo.read_pipe().contains("interrupt"), "not written late");
}

#[test]
fn an_interrupt_line_saved_unsent_whose_request_gave_up_is_not_sent_at_a_restart() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    offer_blocker(&mut w, "first");
    let started = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    fifo.read_pipe();
    w.track_event(Event::Taken { marker: started }).unwrap();
    let (reply, _) = mpsc::channel();
    w.interrupt(Address::Person("ada".into()), None, now_ms() + 50, reply);
    assert!(w.state.pipe.pending[0].control);
    // atmd dies before the line goes out, and comes back after the request has given up.
    w.checkpoint().unwrap();
    drop(w);
    thread::sleep(Duration::from_millis(100));
    let mut w = fifo.worker(false);
    w.rebuild().unwrap();
    recover(&mut w);
    assert!(!fifo.read_pipe().contains("interrupt"), "not written late");
    assert!(w.state.tracker.control().is_none());
}

#[test]
fn an_interrupt_line_lost_at_a_restart_is_written_again_for_the_next_interrupt() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    offer_blocker(&mut w, "first");
    let started = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    fifo.read_pipe();
    w.track_event(Event::Taken { marker: started }).unwrap();
    let me = Address::Person("ada".into());
    let (reply, _) = mpsc::channel();
    w.interrupt(me.clone(), None, u64::MAX, reply);
    // As write_pending leaves it just before the line goes out: saved as uncertain. atmd dies here.
    w.state.pipe.pending[0].uncertain = true;
    w.checkpoint().unwrap();
    drop(w);
    let mut w = fifo.worker(false);
    w.rebuild().unwrap();
    w.repair_pending().unwrap();
    assert!(w.state.pipe.pending.is_empty(), "not sent again");
    // Nothing answers a line that may never have gone out: the next interrupt writes one, and is answered.
    let (reply, outcome) = mpsc::channel();
    w.interrupt(me, None, u64::MAX, reply);
    let control = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    assert!(fifo.read_pipe().contains("interrupt"));
    w.track_event(Event::Interrupt {
        marker: control,
        error: None,
    })
    .unwrap();
    // A yes is not yet an interrupted turn: the outcome is the turn's end.
    assert!(outcome.try_recv().is_err());
    w.track_event(Event::Answered {
        text: String::new(),
        error: Some(atm_core::harness::ABORTED.into()),
    })
    .unwrap();
    assert_eq!(outcome.try_recv().unwrap().unwrap(), (1, 0));
}

#[test]
fn a_control_line_that_may_have_gone_out_is_not_sent_again() {
    let mut fifo = Fifo::new();
    let line = "{\"type\":\"abort\"}\n".to_owned();
    let mut w = fifo.worker(true);
    // As write_pending leaves it while the line goes out: saved as uncertain first.
    let mut pending = Pending::control("marker".into(), line.clone());
    pending.uncertain = true;
    w.state.pipe.pending.push_back(pending);
    w.checkpoint().unwrap();
    w.state
        .pipe
        .fd
        .as_mut()
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
    drop(w); // A kill here: the line went out, the saved queue still has it.
    let mut w = fifo.worker(false);
    w.repair_pending().unwrap();
    w.write_pending().unwrap();
    let mut out = Vec::new();
    fifo.drain(&mut out);
    assert_eq!(out, line.as_bytes(), "once");
    assert!(w.state.pipe.pending.is_empty());
}

#[test]
fn a_known_partial_write_after_denied_growth_resumes_at_its_saved_cursor() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    w.state.pipe.resize = Some(deny_growth);
    let line = "x".repeat(w.state.pipe.capacity) + "\n";
    w.state
        .pipe
        .pending
        .push_back(Pending::new("marker".into(), line.clone()));
    w.write_pending().unwrap();
    let mut out = Vec::new();
    fifo.drain(&mut out);
    assert!(!out.is_empty() && out.len() < line.len());
    drop(w);
    let mut w = fifo.worker(false);
    assert_eq!(w.state.pipe.pending[0].written, out.len());
    assert!(!w.state.pipe.pending[0].uncertain);
    w.repair_pending().unwrap();
    while !w.state.pipe.pending.is_empty() {
        w.write_pending().unwrap();
        fifo.drain(&mut out);
    }
    assert_eq!(out, line.as_bytes());
}

#[test]
fn an_uncertain_partial_write_replays_cleanly_even_when_the_reopened_pipe_is_larger() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let page = launcher::page_size();
    // Shrinking an empty private FIFO does not need any of the user's pipe budget.
    launcher::set_pipe_size(&fifo.reader, page).unwrap();
    w.state.pipe.capacity = launcher::pipe_size(&fifo.reader).unwrap();
    let line = "x".repeat(w.state.pipe.capacity) + "\n";
    w.state
        .pipe
        .pending
        .push_back(Pending::new("marker".into(), line.clone()));
    assert!(
        w.state
            .pipe
            .prepare_write(WritePolicy::Replay)
            .unwrap()
            .unwrap()
            .checkpoint
    );
    w.checkpoint().unwrap();
    let bytes = w
        .state
        .pipe
        .fd
        .as_mut()
        .unwrap()
        .write(line.as_bytes())
        .unwrap();
    assert!(bytes > 0 && bytes < line.len());
    drop(w); // A kill here leaves the saved cursor behind the bytes in the FIFO.
    let mut w = fifo.worker(false);
    let actual = w.state.pipe.capacity;
    // Simulate a successful enlargement for recovery's decision, even on a budget-bound kernel.
    // Restore the true capacity before doing any further I/O.
    w.state.pipe.capacity = line.len() + 2 * page;
    w.repair_pending().unwrap();
    w.state.pipe.capacity = actual;
    let mut out = Vec::new();
    fifo.drain(&mut out);
    while !w.state.pipe.pending.is_empty() {
        w.write_pending().unwrap();
        fifo.drain(&mut out);
    }
    assert_eq!(
        out.get(bytes),
        Some(&b'\n'),
        "replay was joined to the stale fragment"
    );
    assert_eq!(
        out,
        format!("{}\n{line}", line.get(..bytes).unwrap()).as_bytes()
    );
}

/// The content of the one line waiting for the agent's pipe, as claude is given it.
fn claude_content(w: &Worker) -> String {
    assert_eq!(w.state.pipe.pending.len(), 1);
    let line: serde_json::Value = serde_json::from_str(&w.state.pipe.pending[0].line).unwrap();
    line["message"]["content"].as_str().unwrap().to_owned()
}

/// claude takes the waiting line, then answers it with `result` after `before` (lines of its own output).
fn claude_turn(fifo: &mut Fifo, w: &mut Worker, before: &[&str], result: &str) {
    let marker = w.state.pipe.pending[0].marker.clone();
    w.write_pending().unwrap();
    fifo.read_pipe();
    let mut lines = vec![format!(
        r#"{{"type":"command_lifecycle","command_uuid":"{marker}","state":"started"}}"#
    )];
    lines.extend(before.iter().map(|line| line.to_string()));
    let result =
        serde_json::json!({"type":"result","subtype":"success","is_error":false,"result":result});
    lines.push(result.to_string());
    fifo.agy_output(w, &lines.join("\n"));
}

/// The bodies of the messages stored after `after`.
#[cfg(feature = "agy")]
fn bodies_after(w: &Worker, after: u64) -> Vec<String> {
    w.ctx
        .store
        .after(after)
        .into_iter()
        .map(|m| m.body)
        .collect()
}

#[test]
fn a_persons_command_reaches_claude_as_the_bare_text() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    let id = offer(&mut w, "  /compact keep the plan\n", false);
    assert_eq!(claude_content(&w), "/compact keep the plan");
    claude_turn(&mut fifo, &mut w, &[], "");
    // The command stays in the history, and its turn answers the person as any turn does.
    assert_eq!(
        w.ctx.store.get(&id).unwrap().body,
        "  /compact keep the plan\n"
    );
    let replies = w.ctx.store.after(id.number());
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].reply_to, Some(id));
    assert_eq!(replies[0].body, "/compact keep the plan done");
    assert!(!replies[0].notice);
    // The next message is the first in words: it carries the intro.
    offer(&mut w, "hello", false);
    assert!(claude_content(&w).starts_with("[You are the agent \"x\""));
}

#[test]
fn after_claude_clears_the_next_message_carries_the_intro_again() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker(true);
    offer(&mut w, "the codeword is PEACH", false);
    assert!(claude_content(&w).starts_with("[You are the agent"));
    claude_turn(&mut fifo, &mut w, &[], "noted");
    offer(&mut w, "/clear", false);
    assert_eq!(claude_content(&w), "/clear");
    let reset = r#"{"type":"conversation_reset","trigger":"clear","new_conversation_id":"c2"}"#;
    claude_turn(&mut fifo, &mut w, &[reset], "");
    offer(&mut w, "what is the codeword?", false);
    assert!(claude_content(&w).starts_with("[You are the agent"));
}

#[test]
fn a_model_or_effort_claude_changes_is_what_the_record_says() {
    let mut fifo = Fifo::new();
    let registry = crate::registry::Registry::new(fifo.paths.clone());
    registry.put(&fifo.record).unwrap();
    let mut w = fifo.worker(true);
    let init = |model: &str| format!(r#"{{"type":"system","subtype":"init","model":"{model}"}}"#);
    let haiku = init("claude-haiku-5-5");
    offer(&mut w, "/model bogus", false);
    claude_turn(&mut fifo, &mut w, &[&haiku], "Model 'bogus' not found");
    offer(&mut w, "/effort bogus", false);
    claude_turn(&mut fifo, &mut w, &[&haiku], "Unknown option: bogus");
    let record = registry.get(&fifo.record.id).unwrap().unwrap();
    assert_eq!((record.model, record.effort), (None, None));
    offer(&mut w, "/model sonnet", false);
    claude_turn(
        &mut fifo,
        &mut w,
        &[&haiku],
        "Set model to `Sonnet 5.5` for this session only",
    );
    offer(&mut w, "/effort low", false);
    let sonnet = init("claude-sonnet-5-5");
    claude_turn(
        &mut fifo,
        &mut w,
        &[&sonnet],
        "Set effort level to low (this session only)",
    );
    let record = registry.get(&fifo.record.id).unwrap().unwrap();
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(record.effort.as_deref(), Some("low"));
    assert_eq!(w.record.model.as_deref(), Some("claude-sonnet-5-5"));
}

#[cfg(feature = "agy")]
#[test]
fn agy_runs_only_a_bare_compact_and_is_never_given_another_command() {
    let mut fifo = Fifo::new();
    let mut w = fifo.agy(true);
    w.harness = "agy".into();
    let after = w.ctx.store.last_number();
    let clear = offer(&mut w, "/clear", false);
    assert!(w.state.pipe.pending.is_empty());
    assert!(!w.state.tracker.busy());
    let refusal = w.ctx.store.after(clear.number());
    assert_eq!(refusal[0].body, "agy can't run /clear");
    assert_eq!(refusal[0].reply_to, Some(clear));
    assert!(refusal[0].notice);
    offer(&mut w, "/compact now", false);
    assert!(w.state.pipe.pending.is_empty());
    offer(&mut w, "/compact", false);
    w.write_pending().unwrap();
    assert_eq!(
        fifo.read_pipe(),
        "{\"event\":\"user\",\"message\":{\"content\":\"/compact\"}}\n"
    );
    assert_eq!(
        bodies_after(&w, after)[1..4],
        [
            "agy can't run /clear",
            "/compact now",
            "agy can't run /compact now"
        ]
    );
}

#[cfg(feature = "pi")]
#[test]
fn pi_is_given_no_command_yet() {
    let fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(atm_pi_adapter::Pi::default()), true);
    w.harness = "pi".into();
    let id = offer(&mut w, "/compact", false);
    assert!(w.state.pipe.pending.is_empty());
    let refusal = w.ctx.store.after(id.number());
    assert_eq!(refusal[0].body, "/compact is not supported on pi yet");
}

/// A harness that opens a session before any message, names it in every message's line, and takes nothing while it
/// runs a turn.
#[derive(Default)]
struct Sessioned {
    session: Option<String>,
}

impl atm_core::harness::SessionDialect for Sessioned {
    fn open(&self, dir: &Path) -> String {
        format!("open {}\n", dir.display())
    }
    fn opened(&self) -> bool {
        self.session.is_some()
    }
}

impl Dialect for Sessioned {
    fn ack_mode(&mut self) -> atm_core::harness::AckMode<'_> {
        atm_core::harness::AckMode::Receipts
    }
    fn line(&self, marker: &str, _text: &str, _busy: bool) -> String {
        format!("{} {marker}\n", self.session.as_deref().unwrap_or("NONE"))
    }
    fn read(&mut self, line: &str) -> Vec<Event> {
        match line.trim_end().split_once(' ') {
            Some(("session", id)) => {
                self.session.get_or_insert_with(|| id.to_owned());
                Vec::new()
            }
            Some(("taken", marker)) => vec![Event::Taken {
                marker: marker.into(),
            }],
            Some(("answered", text)) => vec![Event::Answered {
                text: text.into(),
                error: None,
            }],
            _ => Vec::new(),
        }
    }
    fn save(&self) -> serde_json::Value {
        serde_json::json!(self.session)
    }
    fn restore(&mut self, saved: &serde_json::Value) {
        self.session = saved.as_str().map(str::to_owned);
    }
    fn session(&self) -> Option<&dyn atm_core::harness::SessionDialect> {
        Some(self)
    }
    fn mid_turn(&self) -> bool {
        false
    }
}

fn waiting(w: &mut Worker, body: &str, blocker: bool) -> MessageId {
    let message = w
        .ctx
        .store
        .append(Draft {
            firing: None,
            sent_at: None,
            from: Address::Person("sender".into()),
            to: w.me.clone(),
            body: body.into(),
            reply_to: None,
            blocker,
            fyi: false,
            notice: false,
            final_text: false,
        })
        .unwrap();
    w.state.tracker.offer(&message);
    message.id
}

/// One round of the worker's loop: what is due, then what the pipe takes.
fn round(w: &mut Worker, fifo: &mut Fifo) -> String {
    w.dispatch(now_ms()).unwrap();
    w.write_pending().unwrap();
    fifo.read_pipe()
}

#[test]
fn a_session_is_opened_once_before_any_message_is_written() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
    waiting(&mut w, "first", false);
    let opening = format!("open {}\n", fifo.record.dir.display());
    assert_eq!(round(&mut w, &mut fifo), opening);
    assert_eq!(round(&mut w, &mut fifo), "", "nothing until it is open");
    assert!(w.state.tracker.untaken().len() == 1 && w.state.pipe.is_empty());
    fifo.agy_output(&mut w, "session s1");
    let line = round(&mut w, &mut fifo);
    assert!(line.starts_with("s1 "), "{line}");
    assert_eq!(line.lines().count(), 1, "the session is not opened twice");
}

#[test]
fn an_opening_written_whole_is_not_written_again_after_a_restart() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
    let opening = format!("open {}\n", fifo.record.dir.display());
    assert_eq!(round(&mut w, &mut fifo), opening);
    w.checkpoint().unwrap();
    drop(w);
    // The harness has not answered yet, but the lines are in its pipe: the next atmd waits for the answer.
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
    recover(&mut w);
    waiting(&mut w, "first", false);
    assert_eq!(
        round(&mut w, &mut fifo),
        "",
        "neither an opening nor a message"
    );
    fifo.agy_output(&mut w, "session s1");
    w.checkpoint().unwrap();
    drop(w);
    // Answered and saved: a later atmd restores the session and opens nothing.
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
    recover(&mut w);
    assert!(round(&mut w, &mut fifo).starts_with("s1 "));
}

#[test]
fn an_opening_that_may_have_gone_out_is_asked_again_after_a_restart_unless_it_was_answered() {
    let opening = |fifo: &Fifo| format!("open {}\n", fifo.record.dir.display());
    // As write_pending leaves it just before the lines go out: saved as uncertain. atmd dies here.
    let saved_uncertain = |fifo: &Fifo| {
        let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
        w.dispatch(now_ms()).unwrap();
        w.state.pipe.pending[0].uncertain = true;
        w.checkpoint().unwrap();
    };

    let mut fifo = Fifo::new();
    saved_uncertain(&fifo);
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
    recover(&mut w);
    // A newline first: part of the old lines may sit in the pipe.
    assert_eq!(fifo.read_pipe(), format!("\n{}", opening(&fifo)));
    assert_eq!(round(&mut w, &mut fifo), "", "asked again once only");
    // The harness had the first after all and answers both: the first answer stands.
    fifo.agy_output(&mut w, "session s1");
    fifo.agy_output(&mut w, "session s2");
    waiting(&mut w, "first", false);
    assert!(round(&mut w, &mut fifo).starts_with("s1 "));

    // The answer is already in the output: there is a session, and nothing is asked.
    let mut fifo = Fifo::new();
    saved_uncertain(&fifo);
    let mut output = OpenOptions::new()
        .append(true)
        .open(&fifo.record.output)
        .unwrap();
    writeln!(output, "session s1").unwrap();
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
    recover(&mut w);
    assert_eq!(fifo.read_pipe(), "");
    waiting(&mut w, "first", false);
    assert!(round(&mut w, &mut fifo).starts_with("s1 "));
}

#[test]
fn an_opening_saved_unsent_goes_out_once_after_a_restart() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
    w.dispatch(now_ms()).unwrap();
    w.checkpoint().unwrap();
    drop(w);
    // Queued and saved, none of it written: recovery writes it, and the next round must not write another.
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
    recover(&mut w);
    let opening = format!("open {}\n", fifo.record.dir.display());
    assert_eq!(fifo.read_pipe(), opening);
    assert_eq!(round(&mut w, &mut fifo), "", "not opened a second time");
}

#[test]
fn an_opening_in_a_state_saved_without_its_marker_is_still_not_made_twice() {
    for uncertain in [false, true] {
        let mut fifo = Fifo::new();
        let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
        w.dispatch(now_ms()).unwrap();
        // As saved before the marker was kept: the opening is in the pipe, and nothing names it.
        w.state.opening = None;
        w.state.pipe.pending[0].uncertain = uncertain;
        w.checkpoint().unwrap();
        drop(w);
        let mut w = fifo.worker_with(Box::new(Sessioned::default()), false);
        recover(&mut w);
        let opening = format!("open {}\n", fifo.record.dir.display());
        let written = if uncertain {
            format!("\n{opening}")
        } else {
            opening
        };
        assert_eq!(fifo.read_pipe(), written);
        assert_eq!(round(&mut w, &mut fifo), "", "not opened a second time");
    }
}

#[test]
fn nothing_is_written_into_the_open_turn_of_a_harness_that_takes_nothing_mid_turn() {
    let mut fifo = Fifo::new();
    let mut w = fifo.worker_with(Box::new(Sessioned::default()), true);
    round(&mut w, &mut fifo);
    fifo.agy_output(&mut w, "session s1");
    waiting(&mut w, "first", false);
    let first = round(&mut w, &mut fifo);
    let marker = first.trim_end().strip_prefix("s1 ").unwrap().to_owned();
    fifo.agy_output(&mut w, &format!("taken {marker}"));
    assert!(w.state.tracker.open());
    let blocker = waiting(&mut w, "urgent", true);
    assert_eq!(round(&mut w, &mut fifo), "", "a blocker is not slipped in");
    assert!(w.state.tracker.untaken().contains(&blocker));
    fifo.agy_output(&mut w, "answered done");
    assert!(!w.state.tracker.open());
    let next = round(&mut w, &mut fifo);
    assert!(next.starts_with("s1 ") && next != first, "{next}");
}

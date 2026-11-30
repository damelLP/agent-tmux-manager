//! Durable notice identity and continuous recovery eligibility. The fixtures
//! describe the writer's output without invoking the worker's composer.
#![allow(clippy::unwrap_used)] // test fixture builders may panic
use atm_org::channel_policy::{ChannelCommand, ChannelRefusal, PostRequest, PostTarget};
use atm_org::*;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

const BASE: u64 = 14_000_000;

fn at() -> DateTime<Utc> {
    // Equal timestamps on purpose: ordering is by journal prefix.
    "2026-11-26T05:00:00Z".parse().unwrap()
}

fn event(kind: &str, body: Value) -> OrgEvent {
    OrgEvent::from_parts(kind, &body).unwrap().unwrap()
}

#[test]
fn the_optional_keys_round_trip_but_empty_owes_keeps_legacy_bytes() {
    for (kind, legacy) in [
        (
            "task.assigned",
            json!({"task_id":"t4","agent_id":"p/b","by":"owner"}),
        ),
        (
            "task.submitted",
            json!({"task_id":"t4","what":"plan","files":[],"by":"p/b"}),
        ),
        (
            "task.verdict",
            json!({"task_id":"t4","verdict":"accepted","review_task":null,"note":null,"by":"owner"}),
        ),
        (
            "task.state_changed",
            json!({"task_id":"t4","state":"open","reason":null,"by":"owner"}),
        ),
        (
            "channel.posted",
            json!({"channel":"p","author":"owner","session_id":null,"kind":"brief","body":"","attachments":[],"task":"t4","thread":null,"mentions":[],"wake":[],"route":false}),
        ),
    ] {
        assert_eq!(event(kind, legacy.clone()).to_body(), legacy);
        let mut added = legacy.clone();
        if kind == "channel.posted" {
            added["notice"] = json!({"fact":BASE,"slot":0});
        } else {
            added["owes"] = json!([]);
            assert_eq!(event(kind, added.clone()).to_body(), legacy);
            added["owes"] = json!([slot("p/b", "brief", "t4", json!({}))]);
        }
        assert_eq!(event(kind, added.clone()).to_body(), added, "{kind}");
    }
}

fn slot(to: &str, purpose: &str, task: &str, extra: Value) -> Value {
    let kind = match purpose {
        "brief" | "report" | "answer" => purpose,
        _ => "note",
    };
    let mut s =
        json!({"to":to,"purpose":purpose,"kind":kind,"body":"","attachments":[],"task":task});
    for (k, v) in extra.as_object().unwrap() {
        s[k] = v.clone();
    }
    s
}

fn assignment(task: &str, agent: &str, slots: Vec<Value>) -> OrgEvent {
    event(
        "task.assigned",
        json!({"task_id":task,"agent_id":agent,"by":"owner","owes":slots}),
    )
}

fn transition(task: &str, state: &str, slots: Vec<Value>) -> OrgEvent {
    event(
        "task.state_changed",
        json!({"task_id":task,"state":state,"reason":null,"by":"owner","owes":slots}),
    )
}

fn create(kind: &str, judges: Option<&str>) -> OrgEvent {
    event(
        "task.created",
        json!({"title":"Test","kind":kind,"creator":"p/a","parent":null,"judges":judges,"measure":{"kind":"owner"},"budget":null,"files":[],"rests_on":null}),
    )
}

struct History {
    state: OrgState,
    facts: Vec<(u64, OrgEvent)>,
}

impl History {
    fn new() -> Self {
        let mut h = Self {
            state: OrgState::default(),
            facts: Vec::new(),
        };
        h.add(event(
            "project.registered",
            json!({"project_id":"p","root":"/p"}),
        ));
        for (n, agent) in ["p/a", "p/b", "p/c"].into_iter().enumerate() {
            h.add(event(
                "agent.adopted",
                json!({"agent_id":agent,"pane":format!("%{n}"),"session_id":null}),
            ));
        }
        h
    }

    fn add(&mut self, f: OrgEvent) -> u64 {
        let seq = BASE + self.facts.len() as u64;
        self.state.apply(seq, at(), &f).unwrap();
        self.facts.push((seq, f));
        seq
    }

    fn create(&mut self, kind: &str, judges: Option<&str>) -> String {
        format!("t{}", self.add(create(kind, judges)))
    }

    fn check(&self, task: Option<&str>, expected: &[(u64, u64, &str, &str, bool)]) {
        let task = task.map(|t| t.parse::<TaskId>().unwrap());
        let check = |state: &OrgState| {
            let actual: Vec<_> = state
                .owed_notices(task.as_ref(), None)
                .map(|(key, owing, _, slot, trusted)| {
                    (
                        key.fact,
                        key.slot,
                        owing.to_string(),
                        slot.purpose.clone(),
                        trusted,
                    )
                })
                .collect();
            let expected: Vec<_> = expected
                .iter()
                .map(|&(fact, slot, owing, purpose, trusted)| {
                    (fact, slot, owing.to_owned(), purpose.to_owned(), trusted)
                })
                .collect();
            assert_eq!(actual, expected);
        };
        check(&self.state);
        let mut replay = OrgState::default();
        for (seq, f) in &self.facts {
            replay
                .apply(*seq, at(), &event(f.kind(), f.to_body()))
                .unwrap();
        }
        check(&replay);
    }
}

fn submitted(task: &str, slots: Vec<Value>) -> OrgEvent {
    event(
        "task.submitted",
        json!({"task_id":task,"what":"plan","files":[],"by":"p/b","owes":slots}),
    )
}

fn verdict(task: &str, verdict: &str, slots: Vec<Value>) -> OrgEvent {
    event(
        "task.verdict",
        json!({"task_id":task,"verdict":verdict,"review_task":null,"note":null,"by":"owner","owes":slots}),
    )
}

fn review_started(task: &str, review: &str) -> OrgEvent {
    event(
        "task.review_started",
        json!({"task_id":task,"review_task":review,"by":"owner"}),
    )
}

#[test]
fn a_returning_answer_or_prior_holder_does_not_revive_debt() {
    let mut h = History::new();
    let task = h.create("work", None);
    let brief = h.add(assignment(
        &task,
        "p/b",
        vec![slot("p/b", "brief", &task, json!({}))],
    ));
    let report = h.add(submitted(
        &task,
        vec![slot("p/a", "report", &task, json!({}))],
    ));
    let answer = h.add(verdict(
        &task,
        "accepted",
        vec![slot("p/b", "answer", &task, json!({"state":"working"}))],
    ));
    let b = (brief, 0, task.as_str(), "brief", true);
    let r = (report, 0, task.as_str(), "report", true);
    h.check(None, &[b, r, (answer, 0, &task, "answer", true)]);
    h.add(event(
        "task.reminded",
        json!({"task_id":task,"agent_id":"p/b"}),
    ));
    h.add(event("task.flagged", json!({"task_id":task,"to":"p/a"})));
    h.check(None, &[b, r, (answer, 0, &task, "answer", true)]);
    h.add(transition(&task, "waiting", vec![]));
    h.check(None, &[b, r]);
    h.add(transition(&task, "working", vec![]));
    h.check(None, &[b, r]);
    let reassigned = h.add(assignment(
        &task,
        "p/c",
        vec![
            slot("p/b", "lost", &task, json!({"change":"assigned"})),
            slot(
                "p/a",
                "changed",
                &task,
                json!({"change":"assigned","prior":"p/b"}),
            ),
        ],
    ));
    h.check(
        None,
        &[
            b,
            r,
            (reassigned, 0, &task, "lost", true),
            (reassigned, 1, &task, "changed", true),
        ],
    );
    h.add(assignment(&task, "p/b", vec![]));
    h.check(None, &[b, r]);
    h.add(assignment(&task, "p/c", vec![]));
    h.check(None, &[b, r]);
    assert_eq!(
        h.state
            .notice_slot(NoticeKey {
                fact: reassigned,
                slot: 1
            })
            .unwrap()
            .purpose,
        "changed"
    );
}

#[test]
fn a_single_reader_can_owe_slots_on_both_tasks_and_either_dependency_can_lapse_review() {
    for interference in ["relink", "new_holder", "no_holder", "submitted"] {
        let mut h = History::new();
        let task = h.create("work", None);
        let review = h.create("review", Some(&task));
        h.add(assignment(&task, "p/b", vec![]));
        h.add(submitted(&task, vec![]));
        h.add(assignment(&review, "p/a", vec![]));
        h.add(review_started(&task, &review));
        let fact = h.add(transition(
            &task,
            "cancelled",
            vec![
                slot("p/b", "lost", &task, json!({"change":"cancelled"})),
                slot("p/a", "changed", &task, json!({"change":"cancelled"})),
                slot("p/a", "review_superseded", &review, json!({})),
            ],
        ));
        let lost = (fact, 0, task.as_str(), "lost", true);
        let changed = (fact, 1, task.as_str(), "changed", true);
        let superseded = (fact, 2, task.as_str(), "review_superseded", true);
        h.check(Some(&task), &[lost, changed, superseded]);
        h.check(Some(&review), &[superseded]);
        let remaining: Vec<_> = h
            .state
            .owed_notices(
                Some(&task.parse().unwrap()),
                Some(NoticeKey { fact, slot: 1 }),
            )
            .map(|(k, _, _, _, _)| k.slot)
            .collect();
        assert_eq!(remaining, vec![2]);
        let checker = match interference {
            "relink" => review_started(&task, &review),
            "new_holder" => assignment(&review, "p/c", vec![]),
            "no_holder" => transition(&review, "open", vec![]),
            "submitted" => submitted(&review, vec![]),
            _ => unreachable!(),
        };
        h.add(checker);
        h.check(Some(&review), &[]);
        h.add(transition(&task, "cancelled", vec![]));
        h.add(assignment(&review, "p/a", vec![]));
        h.check(Some(&review), &[]);
        let retained = [lost, changed];
        h.check(
            Some(&task),
            if interference == "relink" {
                &[]
            } else {
                &retained
            },
        );
    }
}

#[test]
fn unknown_and_untrusted_recipes_stay_owed_without_behaving_like_a_valid_withdrawal() {
    let mut h = History::new();
    let task = h.create("work", None);
    h.add(assignment(&task, "p/b", vec![]));
    h.add(submitted(&task, vec![]));
    let fact = h.add(transition(
        &task,
        "working",
        vec![
            slot(
                "p/a",
                "changed",
                &task,
                json!({"change":"submission_withdrawn","prior":"p/b"}),
            ),
            slot(
                "p/b",
                "changed",
                &task,
                json!({"change":"submission_withdrawn"}),
            ),
            slot("p/c", "future_purpose", &task, json!({})),
        ],
    ));
    let malformed = (fact, 1, task.as_str(), "changed", false);
    let unknown = (fact, 2, task.as_str(), "future_purpose", true);
    h.check(
        None,
        &[(fact, 0, &task, "changed", true), malformed, unknown],
    );
    h.add(assignment(&task, "p/c", vec![]));
    h.check(None, &[malformed, unknown]);
    h.add(assignment(&task, "p/b", vec![]));
    h.add(transition(&task, "working", vec![]));
    h.check(None, &[malformed, unknown]);
}

#[test]
fn an_indirect_overrule_lapses_an_answer_but_live_payment_is_still_legal() {
    let mut h = History::new();
    let task = h.create("work", None);
    h.add(assignment(&task, "p/b", vec![]));
    h.add(submitted(&task, vec![]));
    let fact = h.add(verdict(
        &task,
        "accepted",
        vec![slot("p/b", "answer", &task, json!({"state":"working"}))],
    ));
    h.check(None, &[(fact, 0, &task, "answer", true)]);
    let decision = h.add(event("decision.requested", json!({"requester":"p/a","title":"Which?","kind":"plan","context":"A or B","files":[],"options":["a","b"],"recommended":"a","may_be_undone":true,"changes_intent":false,"deadline":null})));
    h.add(event("decision.overruled", json!({"decision_id":format!("d{decision}"),"option":"b","by":"owner","note":null,"standing_rule":false,"redo_tasks":[task]})));
    h.check(None, &[]);
    h.add(assignment(&task, "p/b", vec![]));
    h.add(transition(&task, "working", vec![]));
    h.check(None, &[]);
    let key = NoticeKey { fact, slot: 0 };
    let post = h
        .state
        .decide(
            &command(PostRequest {
                target: PostTarget::Direct("p/b".parse().unwrap()),
                author: Address::Owner,
                kind: MessageKind::Answer,
                body: "Late worker".into(),
                attachments: vec![],
                task: Some(task.parse().unwrap()),
                tags: vec!["p/b".into()],
                groups: Default::default(),
                decision: None,
                client_key: None,
                notice: Some(key),
                also_in_chat: false,
                no_route: true,
                internal: true,
            }),
            at(),
        )
        .unwrap()
        .remove(0);
    let post_seq = h.add(post);
    assert_eq!(
        h.state.notice_post(key).unwrap().id,
        MessageId::new(post_seq)
    );
    h.check(None, &[]);
}

fn command(request: PostRequest) -> OrgCommand {
    OrgCommand::Channel(ChannelCommand::Post(Box::new(request)))
}

#[test]
fn one_original_post_settles_both_canonical_targets_even_after_remove() {
    let mut h = History::new();
    let task = h.create("work", None);
    let fact = h.add(assignment(
        &task,
        "p/b",
        vec![
            slot("p/b", "brief", &task, json!({})),
            slot("p/a", "future", &task, json!({})),
        ],
    ));
    let key = NoticeKey { fact, slot: 0 };
    let request = PostRequest {
        target: PostTarget::Direct("p/b".parse().unwrap()),
        author: Address::Owner,
        kind: MessageKind::Brief,
        task: Some(task.parse().unwrap()),
        body: "chosen from a later snapshot".into(),
        attachments: vec!["/later.md".into()],
        tags: vec!["p/b".into()],
        groups: Default::default(),
        decision: None,
        client_key: None,
        also_in_chat: false,
        no_route: true,
        internal: true,
        notice: Some(key),
    };
    let decide = |state: &OrgState, r: PostRequest| state.decide(&command(r), at());
    let mut ordinary = request.clone();
    ordinary.notice = None;
    h.add(decide(&h.state, ordinary).unwrap().remove(0));
    assert!(h.state.notice_post(key).is_none());
    let mut raw = decide(&h.state, request.clone()).unwrap().remove(0);
    for bad_key in [
        NoticeKey {
            fact: fact - 1,
            slot: 0,
        },
        NoticeKey { fact, slot: 2 },
    ] {
        let mut bad = request.clone();
        bad.notice = Some(bad_key);
        assert_eq!(
            decide(&h.state, bad),
            Err(Refusal::Invariant(ApplyError::UnknownNoticeSlot(bad_key)))
        );
        let OrgEvent::ChannelPosted(p) = &mut raw else {
            panic!("not a post")
        };
        p.notice = Some(bad_key);
        let before = h.state.clone();
        assert_eq!(
            h.state.apply(BASE + 100, at(), &raw),
            Err(ApplyError::UnknownNoticeSlot(bad_key))
        );
        assert_eq!(h.state, before);
    }
    let mut unsupported = request.clone();
    unsupported.notice = Some(NoticeKey { fact, slot: 1 });
    assert_eq!(
        decide(&h.state, unsupported),
        Err(Refusal::Channel(ChannelRefusal::UnknownNoticePurpose))
    );
    for (name, damage) in [
        (
            "wrong writer",
            (|r: &mut PostRequest| r.author = "p/a".parse().unwrap()) as fn(&mut PostRequest),
        ),
        ("alternate direct target", |r| {
            r.target = PostTarget::Direct("p/a".parse().unwrap())
        }),
        ("wrong tag", |r| r.tags = vec!["p/a".into()]),
        ("wrong kind", |r| r.kind = MessageKind::Note),
        ("wrong task", |r| r.task = Some("t1".parse().unwrap())),
        ("unrelated channel", |r| {
            r.target = PostTarget::Channel("q".to_string().into())
        }),
        ("reply", |r| {
            r.target = PostTarget::Reply(MessageId::new(123))
        }),
        ("extra tag", |r| r.tags.push("p/c".into())),
        ("group", |r| {
            r.groups.insert(
                ("p".parse().unwrap(), "crew".into()),
                vec!["p/a".parse().unwrap()],
            );
        }),
        ("decision key", |r| {
            r.decision = Some(DecisionStep {
                decision_id: DecisionId::new(41),
                step: "question".into(),
            })
        }),
        ("client key", |r| r.client_key = Some("stable-key".into())),
        ("chat copy", |r| r.also_in_chat = true),
        ("external", |r| r.internal = false),
        ("routable", |r| r.no_route = false),
    ] {
        let mut wrong = request.clone();
        damage(&mut wrong);
        assert_eq!(
            decide(&h.state, wrong),
            Err(Refusal::Channel(ChannelRefusal::NoticeMismatch)),
            "{name}"
        );
    }
    let posted = decide(&h.state, request.clone()).unwrap().remove(0);
    let first = h.add(posted.clone());
    h.add(event(
        "channel.post_edited",
        json!({"post":format!("m{first}"),"actor":"owner","body":"other"}),
    ));
    h.add(event(
        "channel.post_removed",
        json!({"post":format!("m{first}"),"actor":"owner"}),
    ));
    // Raw replay accepts a valid slot reference without re-running admission.
    h.add(posted);
    let original = h.state.notice_post(key).unwrap();
    assert_eq!(original.id, MessageId::new(first));
    assert_eq!(original.content.body, "chosen from a later snapshot");
    assert_eq!(original.content.attachments, ["/later.md"]);
    assert!(decide(&h.state, request.clone()).unwrap().is_empty());
    let mut preferred = request;
    preferred.target = PostTarget::Channel("p".to_string().into());
    assert!(decide(&h.state, preferred).unwrap().is_empty());
    h.check(None, &[(fact, 1, &task, "future", true)]);
}

use atm_external_channels::{
    journal::{
        CustodyAuthorityRecord as Record, CustodyOutcome as Outcome, CustodyPhase as Phase,
        CustodySnapshot as Snapshot, JournalError,
    },
    Epoch, ExternalId,
};

fn id(s: &str) -> ExternalId {
    ExternalId(s.into())
}

fn activated(epoch: u64, opened_ms: u64, expires_ms: u64) -> Record {
    Record::Activated {
        epoch: Epoch(epoch),
        binding_ref: id("binding.a"),
        fence_ref: id("fence_1"),
        opened_ms,
        expires_ms,
    }
}

fn consumed(occurrence: &str, at_ms: u64) -> Record {
    Record::Consumed {
        occurrence: id(occurrence),
        at_ms,
    }
}

fn handed_off(occurrence: &str, outbound: &str, at_ms: u64) -> Record {
    Record::HandedOff {
        occurrence: id(occurrence),
        outbound: id(outbound),
        at_ms,
    }
}

fn outcome(outbound: &str, outcome: Outcome) -> Record {
    Record::Outcome {
        outbound: id(outbound),
        outcome,
    }
}

fn abandoned(outbound: &str) -> Record {
    Record::Abandoned {
        outbound: id(outbound),
    }
}

fn prefix(n: usize) -> Vec<Record> {
    [
        activated(7, 10, 20),
        consumed("occ-1", 12),
        handed_off("occ-1", "op:1", 15),
    ]
    .into_iter()
    .take(n)
    .collect()
}

#[test]
fn exhaustive_phase_and_event_table() {
    let rows = [
        (
            prefix(0),
            Phase::Empty,
            [Some(Phase::Open), None, None, None, None, None],
        ),
        (
            prefix(1),
            Phase::Open,
            [
                None,
                Some(Phase::Consumed),
                None,
                None,
                Some(Phase::Closed),
                None,
            ],
        ),
        (
            prefix(2),
            Phase::Consumed,
            [
                None,
                None,
                Some(Phase::HandedOff),
                None,
                Some(Phase::Closed),
                None,
            ],
        ),
        (
            prefix(3),
            Phase::HandedOff,
            [
                None,
                None,
                None,
                Some(Phase::Settled),
                Some(Phase::Closed),
                None,
            ],
        ),
        (
            {
                let mut r = prefix(3);
                r.push(outcome("op:1", Outcome::ServerAccepted));
                r
            },
            Phase::Settled,
            [None, None, None, None, Some(Phase::Closed), None],
        ),
        (
            {
                let mut r = prefix(1);
                r.push(Record::Closed);
                r
            },
            Phase::Closed,
            [None; 6],
        ),
        (
            {
                let mut r = prefix(2);
                r.push(Record::Closed);
                r
            },
            Phase::Closed,
            [None; 6],
        ),
        (
            {
                let mut r = prefix(3);
                r.extend([outcome("op:1", Outcome::ServerRejected), Record::Closed]);
                r
            },
            Phase::Closed,
            [None; 6],
        ),
        (
            {
                let mut r = prefix(3);
                r.push(Record::Closed);
                r
            },
            Phase::Closed,
            [None, None, None, None, None, Some(Phase::Abandoned)],
        ),
        (
            {
                let mut r = prefix(3);
                r.extend([outcome("op:1", Outcome::Unknown), Record::Closed]);
                r
            },
            Phase::Closed,
            [None, None, None, None, None, Some(Phase::Abandoned)],
        ),
        (
            {
                let mut r = prefix(3);
                r.extend([Record::Closed, abandoned("op:1")]);
                r
            },
            Phase::Abandoned,
            [None; 6],
        ),
    ];
    for (mut history, phase, expected) in rows {
        assert_eq!(Snapshot::validate(&history).unwrap().phase(), phase);
        for (event, (record, expected)) in [
            activated(8, 10, 20),
            consumed("occ-1", 12),
            handed_off("occ-1", "op:1", 15),
            outcome("op:1", Outcome::ServerAccepted),
            Record::Closed,
            abandoned("op:1"),
        ]
        .into_iter()
        .zip(expected)
        .enumerate()
        {
            history.push(record);
            match expected {
                Some(next) => assert_eq!(
                    Snapshot::validate(&history).unwrap().phase(),
                    next,
                    "{phase:?}, event {event}"
                ),
                None => assert!(
                    matches!(
                        Snapshot::validate(&history),
                        Err(JournalError::InvalidTransition)
                    ),
                    "{phase:?}, event {event}"
                ),
            }
            history.pop();
        }
    }
}

#[test]
fn outcomes_are_correlated_terminal_and_never_delivery_findings() {
    for result in [
        Outcome::ServerAccepted,
        Outcome::ServerRejected,
        Outcome::Unknown,
    ] {
        let mut wrong = prefix(3);
        wrong.push(outcome("different-outbound", result));
        assert!(matches!(
            Snapshot::validate(&wrong),
            Err(JournalError::InvalidTransition)
        ));

        let mut history = prefix(3);
        history.push(outcome("op:1", result));
        assert_eq!(
            Snapshot::validate(&history).unwrap().outcome(),
            Some(result)
        );
        history.push(outcome("op:1", Outcome::ServerAccepted));
        assert!(matches!(
            Snapshot::validate(&history),
            Err(JournalError::InvalidTransition)
        ));
        history.pop();
        history.push(Record::Closed);
        assert_eq!(
            Snapshot::validate(&history).unwrap().outcome(),
            Some(result)
        );
        history.push(outcome("op:1", Outcome::ServerRejected));
        assert!(matches!(
            Snapshot::validate(&history),
            Err(JournalError::InvalidTransition)
        ));
        history.pop();
        history.push(abandoned("wrong"));
        assert!(matches!(
            Snapshot::validate(&history),
            Err(JournalError::InvalidTransition)
        ));
        history.pop();
        history.push(abandoned("op:1"));
        if result == Outcome::Unknown {
            let audit = Snapshot::validate(&history).unwrap();
            assert_eq!(audit.phase(), Phase::Abandoned);
            assert_eq!(audit.outcome(), Some(Outcome::Unknown));
            history.push(Record::Closed);
            assert!(matches!(
                Snapshot::validate(&history),
                Err(JournalError::TooLarge)
            ));
        } else {
            assert!(matches!(
                Snapshot::validate(&history),
                Err(JournalError::InvalidTransition)
            ));
        }
    }
}

#[test]
fn window_is_half_open_and_handoff_must_follow_the_same_consumption() {
    for (instant, accepted) in [
        (9, false),
        (10, true),
        (19, true),
        (20, false),
        (u64::MAX, false),
    ] {
        let mut history = prefix(1);
        history.push(consumed("occ-1", instant));
        assert_eq!(
            Snapshot::validate(&history).is_ok(),
            accepted,
            "consume at {instant}"
        );
    }
    for (occ, instant, accepted) in [
        ("wrong", 13, false),
        ("occ-1", 11, false),
        ("occ-1", 12, true),
        ("occ-1", 19, true),
        ("occ-1", 20, false),
    ] {
        let mut history = prefix(2);
        history.push(handed_off(occ, "op:1", instant));
        assert_eq!(
            Snapshot::validate(&history).is_ok(),
            accepted,
            "handoff {occ} at {instant}"
        );
    }
    let edge = [
        activated(u64::MAX, u64::MAX - 1, u64::MAX),
        consumed("a", u64::MAX - 1),
        handed_off("a", "b", u64::MAX - 1),
    ];
    assert_eq!(Snapshot::validate(&edge).unwrap().phase(), Phase::HandedOff);
    for bad in [
        activated(0, 10, 20),
        activated(7, 10, 10),
        activated(7, 20, 10),
    ] {
        assert!(matches!(bad.encode(), Err(JournalError::InvalidRecord)));
        assert!(matches!(
            Snapshot::validate(&[bad]),
            Err(JournalError::InvalidRecord)
        ));
    }
}

#[test]
fn every_restart_is_terminal_even_for_old_and_same_epoch_prefixes() {
    let check = |history: &[Record], phase, outcome| {
        let archived: Vec<_> = history
            .iter()
            .map(|r| Record::decode(&r.encode().unwrap()).unwrap())
            .collect();
        let audit = Snapshot::validate(&archived).unwrap().terminal_on_restart();
        assert_eq!((audit.phase(), audit.outcome()), (phase, outcome));
        let twice = audit.terminal_on_restart();
        assert_eq!((twice.phase(), twice.outcome()), (phase, outcome));
    };
    for n in 0..=3 {
        check(
            &prefix(n),
            Phase::Closed,
            (n == 3).then_some(Outcome::Unknown),
        );
    }
    check(&[activated(1, 10, 20)], Phase::Closed, None);
    for result in [
        Outcome::ServerAccepted,
        Outcome::ServerRejected,
        Outcome::Unknown,
    ] {
        let mut history = prefix(3);
        history.push(outcome("op:1", result));
        check(&history, Phase::Closed, Some(result));
        history.push(Record::Closed);
        check(&history, Phase::Closed, Some(result));
        if result == Outcome::Unknown {
            history.push(abandoned("op:1"));
            check(&history, Phase::Abandoned, Some(Outcome::Unknown));
        }
    }
    let mut interrupted = prefix(3);
    interrupted.push(Record::Closed);
    check(&interrupted, Phase::Closed, Some(Outcome::Unknown));
    assert_eq!(
        Snapshot::validate(&interrupted).unwrap().outcome(),
        Some(Outcome::Unknown)
    );
    let mut consumed_without_handoff = prefix(2);
    consumed_without_handoff.push(Record::Closed);
    check(&consumed_without_handoff, Phase::Closed, None);
}

const VALID: [&str; 8] = [
    r#"{"format":1,"kind":"activated","epoch":7,"binding_ref":"binding.a","fence_ref":"fence_1","opened_ms":10,"expires_ms":20}"#,
    r#"{"format":1,"kind":"consumed","occurrence":"occ-1","at_ms":12}"#,
    r#"{"format":1,"kind":"handed_off","occurrence":"occ-1","outbound":"op:1","at_ms":15}"#,
    r#"{"format":1,"kind":"outcome","outbound":"op:1","outcome":"server_accepted"}"#,
    r#"{"format":1,"kind":"outcome","outbound":"op:1","outcome":"server_rejected"}"#,
    r#"{"format":1,"kind":"outcome","outbound":"op:1","outcome":"unknown"}"#,
    r#"{"format":1,"kind":"closed"}"#,
    r#"{"format":1,"kind":"abandoned","outbound":"op:1"}"#,
];

#[test]
fn codec_roundtrips_every_record_and_rejects_extra_fields_for_each_kind() {
    for (raw, from_rust) in VALID.into_iter().zip([
        activated(7, 10, 20),
        consumed("occ-1", 12),
        handed_off("occ-1", "op:1", 15),
        outcome("op:1", Outcome::ServerAccepted),
        outcome("op:1", Outcome::ServerRejected),
        outcome("op:1", Outcome::Unknown),
        Record::Closed,
        abandoned("op:1"),
    ]) {
        let decoded = Record::decode(raw.as_bytes()).unwrap();
        let encoded = from_rust.encode().unwrap();
        assert_eq!(encoded, decoded.encode().unwrap(), "{raw}");
        assert_eq!(encoded, Record::decode(&encoded).unwrap().encode().unwrap());
        let extra = raw.replacen('{', r#"{"identity_key":"not-a-field","#, 1);
        assert!(
            matches!(
                Record::decode(extra.as_bytes()),
                Err(JournalError::InvalidRecord)
            ),
            "{raw}"
        );
    }
}

#[test]
fn decode_rejects_arrays_duplicates_direct_and_escaped_unknowns_and_coercions() {
    for raw in [
        "",
        "[]",
        "[1,7]",
        "[\"closed\",1]",
        "null",
        "true",
        "42",
        "\"closed\"",
        "{}",
        r#"{"kind":"closed"}"#,
        r#"{"format":1}"#,
        r#"{"format":2,"kind":"closed"}"#,
        r#"{"format":1,"kind":"closed"} {"format":1,"kind":"closed"}"#,
        r#"{"format":1,"kind":"closed"}oops"#,
        r#"{"format":"1","kind":"closed"}"#,
        r#"{"format":null,"kind":"closed"}"#,
        r#"{"format":1,"kind":4}"#,
        r#"{"format":1,"kind":["closed"]}"#,
        r#"{"format":1,"kind":{"closed":null}}"#,
        r#"{"format":1,"kind":"telemetry","epoch":7}"#,
        r#"{"format":1,"kind":"closed","format":1}"#,
        r#"{"format":1,"kind":"closed","f\u006frmat":1}"#,
        r#"{"format":1,"kind":"closed","kind":"closed"}"#,
        r#"{"format":1,"kind":"consumed","occurrence":"a","at_ms":0,"occurrence":"a"}"#,
        r#"{"format":1,"kind":"closed","\u0072aw":"extra"}"#,
        r#"{"format":1,"kind":"closed","outbound":"a"}"#,
        r#"{"format":1,"kind":"consumed","occurrence":"a","at_ms":-1}"#,
        r#"{"format":1,"kind":"consumed","occurrence":"a","at_ms":1.0}"#,
        r#"{"format":1,"kind":"consumed","occurrence":"a","at_ms":18446744073709551616}"#,
        r#"{"format":1,"kind":"consumed","occurrence":null,"at_ms":1}"#,
        r#"{"format":1,"kind":"consumed","occurrence":["a"],"at_ms":1}"#,
        r#"{"format":1,"kind":"consumed","occurrence":"a"}"#,
        r#"{"format":1,"kind":"activated","epoch":0,"binding_ref":"a","fence_ref":"b","opened_ms":1,"expires_ms":2}"#,
        r#"{"format":1,"kind":"activated","epoch":7,"binding_ref":"a","fence_ref":"b","opened_ms":2,"expires_ms":2}"#,
        r#"{"format":1,"kind":"outcome","outbound":"a","outcome":"delivered"}"#,
        r#"{"format":1,"kind":"outcome","outbound":"a","outcome":{"kind":"unknown"}}"#,
        r#"{"format":1,"kind":"outcome","outbound":"a","outcome":{"unknown":null}}"#,
        r#"{"format":1,"kind":"activated","epoch":[7],"binding_ref":"a","fence_ref":"b","opened_ms":1,"expires_ms":2}"#,
        r#"{"format":1,"pin":["a","b","c","d"],"epoch":7,"rows":[]}"#,
    ] {
        assert!(
            matches!(
                Record::decode(raw.as_bytes()),
                Err(JournalError::InvalidRecord)
            ),
            "accepted {raw}"
        );
    }
    assert!(matches!(
        Record::decode(b"{\"format\":1,\"kind\":\"\xff\"}"),
        Err(JournalError::InvalidRecord)
    ));
}

#[test]
fn exact_raw_byte_ceiling_and_reference_grammar_hold_at_all_entry_points() {
    let raw = VALID.get(6).unwrap();
    let mut exact = b" \n\t\r".to_vec();
    exact.extend_from_slice(raw.as_bytes());
    exact.resize(16 * 1024, b' ');
    assert!(matches!(Record::decode(&exact), Ok(Record::Closed)));
    exact.push(b' ');
    assert!(matches!(
        Record::decode(&exact),
        Err(JournalError::TooLarge)
    ));

    let accepted = "Az09-_.:".repeat(16);
    let mut history = prefix(1);
    history.push(consumed(&accepted, 10));
    let bytes = history.last().unwrap().encode().unwrap();
    assert!(Record::decode(&bytes).is_ok());
    assert!(Snapshot::validate(&history).is_ok());
    for rejected in [
        "",
        "white space",
        "x@y",
        "x/y",
        "é",
        "x\u{1}",
        &"a".repeat(129),
    ] {
        let invalid = consumed(rejected, 10);
        assert!(matches!(invalid.encode(), Err(JournalError::InvalidRecord)));
        let mut history = prefix(1);
        history.push(invalid);
        assert!(matches!(
            Snapshot::validate(&history),
            Err(JournalError::InvalidRecord)
        ));
        let raw = serde_json::json!({"format": 1, "kind": "consumed", "occurrence": rejected, "at_ms": 10});
        assert!(matches!(
            Record::decode(raw.to_string().as_bytes()),
            Err(JournalError::InvalidRecord)
        ));
    }
}

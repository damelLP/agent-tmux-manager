#![allow(clippy::unwrap_used)] // test fixture helpers only
mod support;
use atm_org::*;
use serde_json::{json, Value};
use support::time;

const SELF: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PEER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FOREIGN: &str = "cccccccccccccccccccccccccccccccc";

fn replay(state: &mut OrgState, seq: u64, kind: &str, body: &Value) {
    let mut replay = ReplayStats::default();
    replay.apply_parts(state, seq, time(), kind, body).unwrap();
    assert_eq!(replay.applied, 1, "{kind}");
    assert_eq!(replay.skipped_unknown, 0, "{kind}");
}

#[test]
fn first_registration_survives_rebind_and_replay() {
    let lead: AgentId = "p/lead".parse().unwrap();
    let also: AgentId = "a/lead".parse().unwrap();
    let role = support::role();
    let prefix = [
        ("project.registered", json!({"project_id":"p","root":"/p"})),
        ("project.registered", json!({"project_id":"a","root":"/a"})),
        (
            "agent.up_requested",
            json!({"agent_id":"p/lead","role":role}),
        ),
        (
            "agent.adopted",
            json!({"agent_id":"a/lead","pane":"%2","session_id":"initial"}),
        ),
        ("agent.down", json!({"agent_id":"p/lead","reason":"down"})),
        (
            "agent.up_requested",
            json!({"agent_id":"p/lead","role":role}),
        ),
        (
            "agent.pane_created",
            json!({"agent_id":"p/lead","pane":"%1"}),
        ),
        (
            "agent.session_bound",
            json!({"agent_id":"p/lead","session_id":"second"}),
        ),
    ];
    for base in [1, 4_294_967_296] {
        let mut state = OrgState::default();
        let mut history = Vec::new();
        for (seq, (kind, body)) in (base..).zip(&prefix) {
            replay(&mut state, seq, kind, body);
            history.push((seq, *kind, body.clone()));
        }
        let events = state
            .decide(
                &OrgCommand::Respawn {
                    agent_id: lead.clone(),
                    role: role.clone(),
                    reason: "respawn".into(),
                },
                time(),
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        for e in events {
            let seq = base + u64::try_from(history.len()).unwrap();
            let body = e.to_body();
            replay(&mut state, seq, e.kind(), &body);
            history.push((seq, e.kind(), body));
        }
        for (kind, body) in [
            (
                "agent.adopted",
                json!({"agent_id":"a/lead","pane":"%2","session_id":"new"}),
            ),
            (
                "agent.down",
                json!({"agent_id":"p/lead","reason":"still down"}),
            ),
        ] {
            let seq = base + u64::try_from(history.len()).unwrap();
            replay(&mut state, seq, kind, &body);
            history.push((seq, kind, body));
        }
        assert_eq!(
            state.own_seat_entries().collect::<Vec<_>>(),
            [(&lead, base + 2), (&also, base + 3)]
        );
        let p = state.agent(&lead).unwrap();
        assert_eq!(p.status, AgentStatus::Down);
        assert_eq!(p.role.as_ref(), Some(&role));
        assert_eq!(p.pane, None);
        assert_eq!(p.session_id, None);
        let a = state.agent(&also).unwrap();
        assert_eq!(a.status, AgentStatus::Ready);
        assert_eq!(a.role, None);
        assert_eq!(a.pane.as_deref(), Some("%2"));
        assert_eq!(
            a.session_id.as_ref().map(atm_core::SessionId::as_str),
            Some("new")
        );
        let mut restored = OrgState::default();
        for (seq, kind, body) in &history {
            replay(&mut restored, *seq, kind, body);
        }
        assert_eq!(restored, state);
    }
}

fn list(entries: &[(&str, u64)]) -> PeerSeats {
    PeerSeats {
        incarnation: PEER.parse().unwrap(),
        version: entries.last().map_or(0, |entry| entry.1),
        entries: entries
            .iter()
            .map(|&(name, number)| SeatEntry {
                name: name.parse().unwrap(),
                number,
            })
            .collect(),
    }
}

fn install(state: &mut OrgState, seq: u64, list: &PeerSeats) {
    let events = state
        .decide(&OrgCommand::InstallPeerSeats(list.clone()), time())
        .unwrap();
    assert_eq!(events, [OrgEvent::PeerSeatsInstalled(list.clone())]);
    replay(state, seq, events[0].kind(), &events[0].to_body());
}

fn refuse_replay(state: &mut OrgState, seq: u64, fact: OrgEvent) {
    let mut stats = ReplayStats::default();
    let before = state.clone();
    assert!(
        stats
            .apply_parts(state, seq, time(), fact.kind(), &fact.to_body())
            .is_err(),
        "{fact:?}"
    );
    assert_eq!(stats.applied, 0);
    assert_eq!(stats.skipped_unknown, 0);
    assert_eq!(&before, state);
}

#[test]
fn install_decision_and_replay_share_the_extension_rule() {
    let mut s = OrgState::default();
    let inc: Incarnation = SELF.parse().unwrap();
    let pin = PeerBound {
        host: "beta".parse().unwrap(),
        incarnation: PEER.parse().unwrap(),
    };
    let empty = list(&[]);
    let early = list(&[("p/a", 4)]);
    let middle = list(&[("p/a", 4), ("p/b", 6)]);
    let current = list(&[("p/a", 4), ("p/b", 6), ("p/c", 9)]);
    let newer = list(&[("p/a", 4), ("p/b", 6), ("p/c", 9), ("p/d", 12)]);
    let incarnation = OrgEvent::JournalIncarnationSet {
        incarnation: inc.clone(),
    };
    let bound = OrgEvent::PeerBound(pin.clone());
    let i_cmd = OrgCommand::SetJournalIncarnation(inc.clone());
    let b_cmd = OrgCommand::BindPeer(pin.clone());
    assert!(s.decide(&b_cmd, time()).is_err());
    assert!(s
        .decide(&OrgCommand::InstallPeerSeats(empty.clone()), time())
        .is_err());
    refuse_replay(&mut s, 1, bound.clone());
    refuse_replay(&mut s, 1, OrgEvent::PeerSeatsInstalled(empty.clone()));
    assert_eq!(
        s.decide(&i_cmd, time()).unwrap(),
        std::slice::from_ref(&incarnation)
    );
    replay(&mut s, 1, incarnation.kind(), &incarnation.to_body());
    assert_eq!(s.incarnation(), Some(&inc));
    assert!(s.decide(&i_cmd, time()).unwrap().is_empty());
    assert!(s
        .decide(
            &OrgCommand::SetJournalIncarnation(FOREIGN.parse().unwrap()),
            time()
        )
        .is_err());
    refuse_replay(&mut s, 2, incarnation);
    assert_eq!(
        s.decide(&b_cmd, time()).unwrap(),
        std::slice::from_ref(&bound)
    );
    replay(&mut s, 2, bound.kind(), &bound.to_body());
    assert_eq!(s.bound_peer(), Some(&pin));
    assert!(s.decide(&b_cmd, time()).unwrap().is_empty());
    for changed in [
        PeerBound {
            host: "gamma".parse().unwrap(),
            ..pin.clone()
        },
        PeerBound {
            incarnation: FOREIGN.parse().unwrap(),
            ..pin
        },
    ] {
        assert!(s.decide(&OrgCommand::BindPeer(changed), time()).is_err());
    }
    refuse_replay(&mut s, 3, bound);
    let mut first_nonempty = s.clone();
    install(&mut first_nonempty, 3, &current);
    install(&mut s, 3, &empty);
    install(&mut s, 4, &early);
    install(&mut s, 5, &current);
    for already in [empty, early, middle, current.clone()] {
        assert!(s
            .decide(&OrgCommand::InstallPeerSeats(already.clone()), time())
            .unwrap()
            .is_empty());
        refuse_replay(&mut s, 6, OrgEvent::PeerSeatsInstalled(already));
    }
    let mut invalid_name = list(&[("p/a", 4)]);
    invalid_name.entries[0].name.name = "with space".into();
    let mut excessive = newer.clone();
    excessive.entries = (1..=513)
        .map(|number| SeatEntry {
            name: format!("p/a{number}").parse().unwrap(),
            number,
        })
        .collect();
    excessive.version = 513;
    for invalid in [
        list(&[("p/a", 4), ("p/b", 6), ("p/wrong", 9)]),
        list(&[("p/a", 4), ("p/c", 9), ("p/d", 12)]),
        list(&[("p/a", 4), ("p/b", 7), ("p/c", 9), ("p/d", 12)]),
        list(&[("p/a", 4), ("p/x", 5), ("p/b", 6), ("p/c", 9), ("p/d", 12)]),
        list(&[("p/a", 4), ("p/wrong", 6)]),
        list(&[("p/a", 0)]),
        list(&[("p/a", 9_007_199_254_740_992)]),
        list(&[("p/a", 4), ("p/a", 6)]),
        list(&[("p/a", 4), ("p/b", 4)]),
        list(&[("p/a", 4), ("p/b", 3)]),
        PeerSeats {
            version: 13,
            ..newer.clone()
        },
        PeerSeats {
            incarnation: FOREIGN.parse().unwrap(),
            ..newer.clone()
        },
        excessive,
    ] {
        assert!(
            s.decide(&OrgCommand::InstallPeerSeats(invalid.clone()), time())
                .is_err(),
            "{invalid:?}"
        );
        refuse_replay(&mut s, 6, OrgEvent::PeerSeatsInstalled(invalid));
        assert_eq!(s.installed_peer_seats(), Some(&current));
    }
    assert!(s
        .decide(&OrgCommand::InstallPeerSeats(invalid_name), time())
        .is_err());
    install(&mut s, 6, &newer);
    assert_eq!(s.installed_peer_seats(), Some(&newer));
}

#[test]
fn replay_accepts_valid_disk_edit_and_only_marks_exact_local_names() {
    let mut s = OrgState::default();
    for (seq, kind, body) in [
        (
            1,
            "project.registered",
            json!({"project_id":"p","root":"/p"}),
        ),
        (
            2,
            "project.registered",
            json!({"project_id":"q","root":"/q"}),
        ),
        (
            3,
            "agent.adopted",
            json!({"agent_id":"p/worker","pane":"%1","session_id":null}),
        ),
        (
            4,
            "agent.down",
            json!({"agent_id":"p/worker","reason":"done"}),
        ),
        (
            5,
            "agent.adopted",
            json!({"agent_id":"q/worker","pane":"%2","session_id":null}),
        ),
        (6, "journal.incarnation_set", json!({"incarnation":SELF})),
        (7, "peer.bound", json!({"host":"beta","incarnation":PEER})),
        (
            8,
            "peer.seats_installed",
            json!({"incarnation":PEER,"version":4,"entries":[{"name":"p/other","number":4}]}),
        ),
    ] {
        replay(&mut s, seq, kind, &body);
    }
    let before = s.clone();
    let unedited = list(&[("p/other", 4), ("p/workes", 9)]);
    install(&mut s, 9, &unedited);
    let worker = "p/worker".parse().unwrap();
    assert!(!s.held_twice(&worker));
    let mut edited = before;
    replay(
        &mut edited,
        9,
        "peer.seats_installed",
        &json!({"incarnation":PEER,"version":9,"entries":[{"name":"p/other","number":4},{"name":"p/worker","number":9}]}),
    );
    assert!(edited.held_twice(&worker));
    assert!(!edited.held_twice(&"q/worker".parse().unwrap()));
    assert!(!edited.held_twice(&"p/other".parse().unwrap()));
    for incoming in [
        unedited,
        list(&[("p/other", 4), ("p/workes", 9), ("p/extra", 12)]),
    ] {
        assert!(edited
            .decide(&OrgCommand::InstallPeerSeats(incoming), time())
            .is_err());
    }
}

use atm_protocol::{ClientMessage, DaemonMessage, MessageType, PeerFrame, SeatListEntry};
use serde_json::{json, Value};

const INC: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DIGEST: &str = "25ced2b428772594dd7215f5b11aec539cfbcfe5343ab537e9cb4a7e94009ae0";
const HELLO: &str = r#"{"type":"hello","version":2,"host":"tower-1","incarnation":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
const SEATS: &str = r#"{"type":"seats","incarnation":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":4127,"part":0,"parts":1,"digest":"25ced2b428772594dd7215f5b11aec539cfbcfe5343ab537e9cb4a7e94009ae0","entries":[{"name":"same/worker","number":4127}]}"#;
const SEND: &str =
    r#"{"type":"send","id":42,"from":"infra/builder","to":"infra/reviewer","body":"one\ntwo"}"#;
const RECEIPT: &str = r#"{"type":"receipt","id":42,"accepted":true}"#;

#[test]
fn peer_frames_match_the_v2_json_contract_in_both_directions() {
    for (frame, json) in [
        (
            PeerFrame::Hello {
                version: 2,
                host: "tower-1".parse().unwrap(),
                incarnation: INC.into(),
                holds: None,
            },
            HELLO,
        ),
        (
            PeerFrame::Seats {
                incarnation: INC.into(),
                version: 4127,
                part: 0,
                parts: 1,
                digest: DIGEST.into(),
                entries: vec![SeatListEntry {
                    name: "same/worker".into(),
                    number: 4127,
                }],
            },
            SEATS,
        ),
        (
            PeerFrame::Send {
                id: 42,
                from: "infra/builder".into(),
                to: "infra/reviewer".into(),
                body: "one\ntwo".into(),
            },
            SEND,
        ),
        (
            PeerFrame::Receipt {
                id: 42,
                accepted: true,
            },
            RECEIPT,
        ),
    ] {
        assert_eq!(serde_json::to_string(&frame).unwrap(), json);
        assert_eq!(serde_json::from_str::<PeerFrame>(json).unwrap(), frame);
    }
}

#[test]
fn v2_nested_bodies_are_objects_and_omitted_holds_stays_compatible() {
    let hello: Value = serde_json::from_str(HELLO).unwrap();
    let seats: Value = serde_json::from_str(SEATS).unwrap();
    let mut original = hello.clone();
    original["holds"] = json!({"incarnation":INC,"version":4127,"digest":DIGEST});
    let encoded = format!(
        r#"{{"type":"hello","version":2,"host":"tower-1","incarnation":"{INC}","holds":{{"incarnation":"{INC}","version":4127,"digest":"{DIGEST}"}}}}"#
    );
    assert_eq!(
        serde_json::to_string(&serde_json::from_str::<PeerFrame>(&encoded).unwrap()).unwrap(),
        encoded
    );
    for value in [&hello, &original, &seats] {
        let frame: PeerFrame = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&frame).unwrap(), *value);
        let mut future = value.clone();
        future["future"] = json!([false]);
        assert_eq!(serde_json::from_value::<PeerFrame>(future).unwrap(), frame);
    }
    let mut null = hello.clone();
    null["holds"] = Value::Null;
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<PeerFrame>(null).unwrap()).unwrap(),
        hello
    );
    let bad = |mut frame: Value, field: &str, value: Value| {
        frame[field] = value;
        assert!(
            serde_json::from_value::<PeerFrame>(frame.clone()).is_err(),
            "{frame}"
        );
    };
    bad(hello.clone(), "incarnation", json!(1));
    bad(hello.clone(), "holds", json!([INC, 4127, DIGEST]));
    bad(
        hello.clone(),
        "holds",
        json!({"incarnation":INC,"version":4127}),
    );
    bad(seats.clone(), "entries", json!([["same/worker", 4127]]));
    bad(seats.clone(), "entries", json!([{"name":"same/worker"}]));
    bad(
        seats.clone(),
        "entries",
        json!([{"name":"same/worker","number":"4127"}]),
    );
    for (value, fields) in [
        (hello, &["host", "incarnation", "version"][..]),
        (
            seats,
            &[
                "incarnation",
                "version",
                "part",
                "parts",
                "digest",
                "entries",
            ][..],
        ),
    ] {
        for field in fields {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(*field);
            assert!(
                serde_json::from_value::<PeerFrame>(missing.clone()).is_err(),
                "{missing}"
            );
        }
    }
    for number in ["-0", "1.0", "1e0", "-1"] {
        let bad = SEATS.replace("\"number\":4127", &format!("\"number\":{number}"));
        assert!(serde_json::from_str::<PeerFrame>(&bad).is_err(), "{bad}");
    }
}

const UNSUPPORTED_VERSIONS: [u16; 3] = [0, 1, u16::MAX];

#[test]
fn hello_rejects_unsupported_versions_on_decode() {
    for version in UNSUPPORTED_VERSIONS {
        let json = format!(
            r#"{{"type":"hello","version":{version},"host":"tower-1","incarnation":"{INC}"}}"#
        );
        assert!(
            serde_json::from_str::<PeerFrame>(&json).is_err(),
            "accepted {json}"
        );
    }
}

#[test]
fn hello_rejects_unsupported_versions_on_encode() {
    for version in UNSUPPORTED_VERSIONS {
        let frame = PeerFrame::Hello {
            version,
            host: "tower-1".parse().unwrap(),
            incarnation: INC.into(),
            holds: None,
        };
        assert!(
            serde_json::to_string(&frame).is_err(),
            "serialized v{version}"
        );
    }
}

#[test]
fn hello_rejects_invalid_host_id() {
    let json = HELLO.replace("tower-1", "tower:1");
    assert!(serde_json::from_str::<PeerFrame>(&json).is_err());
}

#[test]
fn local_request_is_not_a_peer_frame() {
    let json = r#"{"protocol_version":{"major":1,"minor":1},"type":"request","id":"req-1","method":"org.list","params":null}"#;
    let local: ClientMessage = serde_json::from_str(json).unwrap();
    assert!(matches!(local.message, MessageType::Request { .. }));
    assert_eq!(serde_json::to_string(&local).unwrap(), json);
    assert!(serde_json::from_str::<PeerFrame>(json).is_err());
}

#[test]
fn peer_tags_are_not_local_messages_even_with_a_local_version_field() {
    for json in [HELLO, SEATS, SEND, RECEIPT] {
        assert!(serde_json::from_str::<ClientMessage>(json).is_err());
        assert!(serde_json::from_str::<DaemonMessage>(json).is_err());
        let mut local: serde_json::Value = serde_json::from_str(json).unwrap();
        local["protocol_version"] = serde_json::json!({"major": 1, "minor": 1});
        let local = local.to_string();
        assert!(serde_json::from_str::<ClientMessage>(&local).is_err());
        assert!(serde_json::from_str::<DaemonMessage>(&local).is_err());
    }
}

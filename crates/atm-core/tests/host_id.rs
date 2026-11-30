use atm_core::HostId;

#[test]
fn valid_host_ids_round_trip_as_exact_slugs() {
    for slug in ["a", "7", "7-west-2", "0123456789abcdefghijklmnopqrstuv"] {
        let host: HostId = slug.parse().unwrap();
        let json = format!(r#""{slug}""#);
        assert_eq!(host.to_string(), slug);
        assert_eq!(serde_json::to_string(&host).unwrap(), json);
        assert_eq!(serde_json::from_str::<HostId>(&json).unwrap(), host);
    }
}

const INVALID_SLUGS: &[&str] = &[
    "",
    "-west",
    "West",
    "west:tower",
    "west/tower",
    "west_tower",
    "west.tower",
    "west ",
    "we\nst",
    "wést",
    "0123456789abcdefghijklmnopqrstuvw",
];

#[test]
fn invalid_slugs_fail_parsing() {
    for slug in INVALID_SLUGS {
        assert!(slug.parse::<HostId>().is_err(), "accepted slug {slug:?}");
    }
}

#[test]
fn invalid_slugs_fail_deserialization() {
    for slug in INVALID_SLUGS {
        let json = serde_json::to_string(slug).unwrap();
        assert!(
            serde_json::from_str::<HostId>(&json).is_err(),
            "accepted JSON slug {json}"
        );
    }
}

#[test]
fn host_id_requires_a_json_string() {
    for json in ["null", "42", r#"{"id":"tower"}"#, r#"["tower"]"#] {
        assert!(
            serde_json::from_str::<HostId>(json).is_err(),
            "accepted {json}"
        );
    }
}

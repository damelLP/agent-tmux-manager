#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[path = "address_policy_tests.rs"]
mod address_policy;

const OWN: &str = "chat.example.invalid";

#[test]
fn strict_https_authority_and_path() {
    let refused = [
        "http://page.example.invalid/",
        "HTTPS://page.example.invalid/",
        "https://page.example.invalid:8443/",
        "https://page.example.invalid:0443/",
        "https://user@page.example.invalid/",
        "https://user:password@page.example.invalid/",
        "https://127.0.0.1/",
        "https://[::1]/",
        "https://127.1/",
        "https://0x7f.0.0.0x1/",
        "https://single/",
        "https://box.ts.net/",
        "https://ts.net/",
        "https://box.LOCAL/",
        "https://box.localhost/",
        "https://box.internal/",
        "https://box.home.arpa/",
        "https://home.arpa/",
        "https://box.onion/",
        "https://CHAT.example.invalid:443/",
        "https://page.example.invalid./",
        "https://page..invalid/",
        "https://-page.example.invalid/",
        "https://page-.example.invalid/",
        "https://page%2eexample.invalid/",
        "https://page.example.invalid/a\\b",
        "https://page.example.invalid/a\u{0007}b",
        "https://page.example.invalid/a\nb",
        "https://page.example.invalid/a\"b",
        "https://page.example.invalid/a b",
        "https://page.example.invalid/é",
        "https://café.example.invalid/",
        "https://page.example.invalid/some#fragment",
    ];
    let leaked: Vec<_> = refused
        .into_iter()
        .filter(|url| Url::parse(url, OWN).is_some())
        .collect();
    assert!(leaked.is_empty(), "accepted {leaked:?}");
    for input in [
        "https://page.example.invalid",
        "https://PAGE.example.invalid:443",
        "https://page.example.invalid?next=https://a.invalid:8443/",
        "https://page.example.invalid/a/b?x=%C3%A9&y=%23@foo",
        "https://xn--caf-dma.example.invalid/",
    ] {
        let url = Url::parse(input, OWN).unwrap();
        assert_eq!(url.as_str(), input);
        let expected = if input.contains("xn--") {
            "xn--caf-dma.example.invalid"
        } else {
            "page.example.invalid"
        };
        assert_eq!(url.host(), expected);
    }
}

#[test]
fn url_byte_and_dns_label_limits() {
    let prefix = "https://page.example.invalid/";
    let at_limit = format!("{prefix}{}", "x".repeat(2048 - prefix.len()));
    let accepted = [
        at_limit.clone(),
        format!("https://{}.invalid", "a".repeat(63)),
    ];
    let denied = [
        format!("{at_limit}x"),
        format!("https://{}.invalid", "a".repeat(64)),
    ];
    assert!(accepted.iter().all(|url| Url::parse(url, OWN).is_some()));
    let leaked: Vec<_> = denied
        .iter()
        .filter(|url| Url::parse(url, OWN).is_some())
        .map(String::len)
        .collect();
    assert!(leaked.is_empty(), "accepted inputs of lengths {leaked:?}");
}

#[test]
fn only_public_unicast_addresses_can_be_pinned() {
    let refused = [
        // One input from each IPv4 range in the address table.
        "0.9.8.7",
        "10.2.3.4",
        "100.64.1.2",
        "127.0.0.1",
        "169.254.11.12",
        "172.31.2.3",
        "192.0.0.9",
        "192.0.2.3",
        "192.88.99.3",
        "192.168.4.5",
        "198.19.4.5",
        "198.51.100.6",
        "203.0.113.5",
        "239.2.3.4",
        "241.2.3.4",
        "255.255.255.255",
        // IPv6 special-purpose ranges, including private IPv4 in each transition form.
        "::",
        "::1",
        "::ffff:10.2.3.4",
        "64:ff9b::100.64.1.2",
        "2002:7f00:1::",
        "100::1",
        "2001::1",
        "2001:db8::1",
        "fd7a:115c:a1e0::1",
        "fe80::1",
        "ff02::1",
        // Not in the public IPv6 pool, or in a special-use subrange of that pool.
        "::8.8.8.8",
        "64:ff9b:1::0808:0808",
        "2001:2::1",
        "3fff:2::1",
        "fec0::1",
    ];
    let leaked: Vec<_> = refused
        .into_iter()
        .filter(|s| {
            let ip = s.parse().unwrap();
            public(ip) || pin(&[ip]).is_some()
        })
        .collect();
    assert!(leaked.is_empty(), "accepted {leaked:?}");
    for s in [
        "8.8.8.8",
        "2606:4700:4700::1111",
        "::ffff:8.8.8.8",
        "64:ff9b::8.8.8.8",
        "2002:0808:0808::",
    ] {
        let ip: IpAddr = s.parse().unwrap();
        assert!(public(ip), "refused public {s}");
        assert_eq!(pin(&[ip]), Some(ip.to_canonical()));
    }
}

#[test]
fn empty_and_mixed_dns_answers_never_pin_a_public_prefix() {
    let public = "8.8.8.8".parse().unwrap();
    let private = "10.0.0.1".parse().unwrap();
    assert_eq!(pin(&[]), None);
    assert_eq!(pin(&[public, private]), None);
    assert_eq!(pin(&[private, public]), None);
}

#[test]
fn redirect_revalidates_before_a_fourth_hop() {
    let accepted = "https://next.example.invalid/path";
    let attempts = [
        ("http://next.example.invalid/", 0),
        ("https://next.example.invalid:8443/", 0),
        ("https://127.0.0.1/", 0),
        ("https://100.64.10.11/", 0),
        ("https://chat.example.invalid/", 0),
        ("/relative", 0),
        ("//next.example.invalid/", 0),
        (accepted, 3),
    ];
    let leaked: Vec<_> = attempts
        .into_iter()
        .filter(|(s, hops)| redirect(s, OWN, *hops).is_some())
        .collect();
    assert!(leaked.is_empty(), "accepted {leaked:?}");
    for hops in 0..3 {
        assert_eq!(
            redirect(accepted, OWN, hops).unwrap().host(),
            "next.example.invalid"
        );
    }
}

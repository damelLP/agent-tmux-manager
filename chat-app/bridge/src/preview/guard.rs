//! Address policy snapshot: 2026-11-28. IANA IPv4 and IPv6 Special-Purpose Address
//! Space: Last Updated 2025-10-09; IPv6 Global Unicast Address Space assignments:
//! Last Updated 2025-10-10. Only RIR allocations qualify, not the whole global pool.
//! Recheck the independent registry-row boundary tests when updating this snapshot.

use std::net::{IpAddr, Ipv4Addr};

pub(super) const MAX_URL: usize = 2048;
const LOCAL_NAMES: &[&str] = &[
    "ts.net",
    "local",
    "localhost",
    "internal",
    "home.arpa",
    "onion",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Url {
    input: String,
    host: String,
}

impl Url {
    pub(super) fn parse(input: &str, own_host: &str) -> Option<Self> {
        // Literal in curl's quoted config value, with no fragment or parser-dependent slashes.
        if input.len() > MAX_URL
            || !input
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'\\' | b'"'))
        {
            return None;
        }
        let rest = input.strip_prefix("https://")?;
        let authority = rest.split(['/', '?']).next()?;
        let host = authority
            .strip_suffix(":443")
            .unwrap_or(authority)
            .to_ascii_lowercase();
        if !host.contains('.')
            || !dns_name(&host)
            || host == own_host
            || LOCAL_NAMES.iter().any(|name| {
                host == *name
                    || host
                        .strip_suffix(name)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            })
        {
            return None;
        }
        Some(Self {
            input: input.into(),
            host,
        })
    }

    pub(super) fn host(&self) -> &str {
        &self.host
    }

    pub(super) fn as_str(&self) -> &str {
        &self.input
    }
}

pub(crate) fn own_host(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    dns_name(&host).then_some(host)
}

// A numeric last label also excludes the noncanonical IPv4 spellings curl can parse.
fn dns_name(host: &str) -> bool {
    let last = host.rsplit('.').next().unwrap_or_default();
    host.len() <= 253
        && host.split('.').all(dns_label)
        && !last.bytes().all(|b| b.is_ascii_digit())
        && !last
            .strip_prefix("0x")
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    (1..=223).contains(&a)
        && !matches!(
            (a, b, c),
            (10 | 127, _, _)
                | (100, 64..=127, _)
                | (169, 254, _)
                | (172, 16..=31, _)
                | (192, 0, 0 | 2)
                | (192, 31, 196)
                | (192, 52, 193)
                | (192, 88, 99)
                | (192, 168, _)
                | (192, 175, 48)
                | (198, 18 | 19, _)
                | (198, 51, 100)
                | (203, 0, 113)
        )
}

pub(super) fn public(ip: IpAddr) -> bool {
    let embedded = |hi, lo| public_v4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => match ip.segments() {
            [0, 0, 0, 0, 0, 0xffff, hi, lo]
            | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo]
            | [0x2002, hi, lo, ..] => embedded(hi, lo),
            // Special-purpose exceptions within RIR allocations, before their containing blocks.
            [0x2001, 0xdb8, ..] | [0x2620, 0x4f, 0x8000, ..] => false,
            // Adjacent RIR rows coalesced; holes and all future allocations remain closed.
            [0x2001, 0x0200..=0x0fff | 0x1200..=0x4dff | 0x5000..=0x5fff | 0x8000..=0xbfff, ..]
            | [0x2003, 0..=0x3fff, ..]
            | [0x2400..=0x241f
            | 0x2600..=0x260f
            | 0x2630..=0x263f
            | 0x2800..=0x280f
            | 0x2a00..=0x2a1f
            | 0x2c00..=0x2c0f, ..]
            | [0x2610 | 0x2620, 0..=0x01ff, ..] => true,
            _ => false,
        },
    }
}

pub(super) fn pin(answers: &[IpAddr]) -> Option<IpAddr> {
    let first = answers.first()?;
    answers
        .iter()
        .copied()
        .all(public)
        .then(|| first.to_canonical())
}

pub(super) fn redirect(location: &str, own_host: &str, followed: usize) -> Option<Url> {
    if followed >= 3 {
        return None;
    }
    Url::parse(location, own_host)
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;

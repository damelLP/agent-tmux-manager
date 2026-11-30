//! Independent CIDR oracle transcribed from the 2026-11-28 IANA snapshot.

use super::*;
use std::{collections::BTreeSet, net::Ipv6Addr};

const SPECIAL_V4: &str = "0.0.0.0/8 0.0.0.0/32 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8
169.254.0.0/16 172.16.0.0/12 192.0.0.0/24 192.0.0.0/29 192.0.0.8/32 192.0.0.9/32
192.0.0.10/32 192.0.0.170/32 192.0.0.171/32 192.0.2.0/24 192.31.196.0/24 192.52.193.0/24
192.88.99.0/24 192.88.99.2/32 192.168.0.0/16 192.175.48.0/24 198.18.0.0/15 198.51.100.0/24
203.0.113.0/24 240.0.0.0/4 255.255.255.255/32";
const SPECIAL_V6: &str = "::1/128 ::/128 ::ffff:0:0/96 64:ff9b::/96 64:ff9b:1::/48 100::/64
100:0:0:1::/64 2001::/23 2001::/32 2001:1::1/128 2001:1::2/128 2001:1::3/128 2001:2::/48
2001:3::/32 2001:4:112::/48 2001:10::/28 2001:20::/28 2001:30::/28 2001:db8::/32 2002::/16
2620:4f:8000::/48 3fff::/20 5f00::/16 fc00::/7 fe80::/10";
const RIR: &str = "2001:200::/23 2001:400::/23 2001:600::/23 2001:800::/22 2001:c00::/23
2001:e00::/23 2001:1200::/23 2001:1400::/22 2001:1800::/23 2001:1a00::/23 2001:1c00::/22
2001:2000::/19 2001:4000::/23 2001:4200::/23 2001:4400::/23 2001:4600::/23 2001:4800::/23
2001:4a00::/23 2001:4c00::/23 2001:5000::/20 2001:8000::/19 2001:a000::/20 2001:b000::/20
2003::/18 2400::/12 2410::/12 2600::/12 2610::/23 2620::/23 2630::/12 2800::/12 2a00::/12
2a10::/12 2c00::/12";

fn v6_rows(rows: &str) -> impl Iterator<Item = (u128, u128)> + '_ {
    rows.split_whitespace().map(|row| {
        let (base, bits) = row.split_once('/').unwrap();
        let first = u128::from(base.parse::<Ipv6Addr>().unwrap());
        (
            first,
            first | u128::MAX.checked_shr(bits.parse().unwrap()).unwrap_or(0),
        )
    })
}

fn v4_rows() -> impl Iterator<Item = (u32, u32)> {
    SPECIAL_V4.split_whitespace().map(|row| {
        let (base, bits) = row.split_once('/').unwrap();
        let first = u32::from(base.parse::<Ipv4Addr>().unwrap());
        let last = first | u32::MAX.checked_shr(bits.parse().unwrap()).unwrap_or(0);
        (first, last)
    })
}

fn oracle_v4(addr: u32, special: &[(u32, u32)]) -> bool {
    (0x0100_0000..=0xdfff_ffff).contains(&addr)
        && !special.iter().any(|&(lo, hi)| (lo..=hi).contains(&addr))
}

fn oracle_v6(
    addr: u128,
    rir: &[(u128, u128)],
    special: &[(u128, u128)],
    v4: &[(u32, u32)],
) -> bool {
    // The three embedded formats use the IPv4 policy below the prefix or in groups 2 and 3.
    match addr >> 32 {
        0xffff | 0x0064_ff9b_0000_0000_0000_0000 => oracle_v4(addr as u32, v4),
        _ if addr >> 112 == 0x2002 => oracle_v4((addr >> 80) as u32, v4),
        _ => {
            rir.iter().any(|&(lo, hi)| (lo..=hi).contains(&addr))
                && !special.iter().any(|&(lo, hi)| (lo..=hi).contains(&addr))
        }
    }
}

#[test]
fn ipv6_boundary_sweep_matches_the_snapshot() {
    let rir: Vec<_> = v6_rows(RIR).collect();
    let special: Vec<_> = v6_rows(SPECIAL_V6).collect();
    let v4: Vec<_> = v4_rows().collect();
    let mut checked = 0;
    let mut check = |addr| {
        let ip = Ipv6Addr::from(addr);
        assert_eq!(
            public(ip.into()),
            oracle_v6(addr, &rir, &special, &v4),
            "{ip}"
        );
        checked += 1;
    };
    // Synthetic: independently sample the snapshot's exact edges and each of their first
    // three groups, as well as the gaps that aren't adjacent to any snapshot row.
    let mut groups: [BTreeSet<u16>; 3] = std::array::from_fn(|_| BTreeSet::new());
    for &(lo, hi) in rir.iter().chain(&special) {
        for addr in [lo.wrapping_sub(1), lo, hi, hi.wrapping_add(1)] {
            check(addr);
            for (set, group) in groups.iter_mut().zip(Ipv6Addr::from(addr).segments()) {
                set.extend([group.wrapping_sub(1), group, group.wrapping_add(1)]);
            }
        }
    }
    let [first, second, third] = &mut groups;
    first.extend((0u16..=u16::MAX).step_by(16));
    for set in [&mut *second, &mut *third] {
        set.extend([0, 1, 0x7fff, 0x8000, 0x8001, 0xfffe, 0xffff]);
    }
    for &a in first.iter() {
        for &b in second.iter() {
            for &c in third.iter() {
                let prefix = (u128::from(a) << 112) | (u128::from(b) << 96) | (u128::from(c) << 80);
                for tail in [0, 1, 0x0000_ffff_0000_0000_0000, (1 << 80) - 1] {
                    check(prefix | tail);
                }
            }
        }
    }
    for &(lo, hi) in &v4 {
        for addr in [lo.wrapping_sub(1), lo, hi, hi.wrapping_add(1)] {
            assert_eq!(public(Ipv4Addr::from(addr).into()), oracle_v4(addr, &v4));
            let addr = u128::from(addr);
            for ipv6 in [
                (0xffff << 32) | addr,
                (0x0064_ff9b << 96) | addr,
                (0x0064_ff9b_0001 << 80) | addr,
                (0x2002 << 112) | (addr << 80),
                addr,
            ] {
                check(ipv6);
            }
        }
    }
    eprintln!("Checked {checked} IPv6 addresses against snapshot CIDRs");
}

#[test]
fn special_prefix_endpoints_are_refused_including_embedded_ipv4() {
    for row in SPECIAL_V4.split_whitespace() {
        let (base, bits) = row.split_once('/').unwrap();
        let first = u32::from(base.parse::<Ipv4Addr>().unwrap());
        let last = first | u32::MAX.checked_shr(bits.parse().unwrap()).unwrap_or(0);
        for addr in [first, last] {
            let ip = Ipv4Addr::from(addr);
            for ip in [
                IpAddr::V4(ip),
                ip.to_ipv6_mapped().into(),
                Ipv6Addr::from((0x0064_ff9bu128 << 96) | u128::from(addr)).into(),
                Ipv6Addr::from((0x2002u128 << 112) | (u128::from(addr) << 80)).into(),
            ] {
                assert_eq!(pin(&[ip]), None, "{row} {ip}");
            }
        }
    }
    for (start, end) in v6_rows(SPECIAL_V6) {
        for ip in [start, end].map(Ipv6Addr::from) {
            assert_eq!(pin(&[ip.into()]), None, "{ip}");
        }
    }
    for ip in ["1.0.0.0", "223.255.255.255"] {
        assert!(public(ip.parse().unwrap()));
    }
}

#[test]
fn rir_blocks_and_neighbouring_gaps_follow_the_snapshot() {
    let blocks: Vec<_> = v6_rows(RIR).collect();
    for &(start, end) in &blocks {
        for (addr, allowed) in [
            (start, true),
            (end, true),
            (start - 1, blocks.iter().any(|r| r.1 == start - 1)),
            (end + 1, blocks.iter().any(|r| r.0 == end + 1)),
        ] {
            let ip = Ipv6Addr::from(addr);
            assert_eq!(public(ip.into()), allowed, "{ip}");
        }
    }
    for ip in [
        "4000::1",
        "3ffe::1",
        "2d00::1",
        "3000::1",
        "224.0.0.1",
        "::8.8.8.8",
    ] {
        assert!(!public(ip.parse().unwrap()), "{ip}");
    }
}

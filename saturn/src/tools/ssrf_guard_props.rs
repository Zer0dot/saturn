//! Property tests for the SSRF address policy against an independent oracle:
//! a CIDR table of the documented policy, not the predicate chain under test.

use super::tests::env_guard;
use super::*;
use proptest::prelude::*;
use std::net::{Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Public,
    Grantable,
    HardDenied,
}

/// `(network, prefix_len, class)`; the first matching row wins, so the
/// single-address metadata endpoints precede the ranges that contain them.
const POLICY: &[([u8; 4], u8, Class)] = &[
    ([100, 100, 100, 200], 32, Class::HardDenied), // Alibaba metadata (in CGNAT)
    ([192, 0, 0, 192], 32, Class::HardDenied),     // Oracle metadata
    ([168, 63, 129, 16], 32, Class::HardDenied),   // Azure WireServer
    ([255, 255, 255, 255], 32, Class::HardDenied), // broadcast
    ([0, 0, 0, 0], 8, Class::HardDenied),          // "this network"
    ([127, 0, 0, 0], 8, Class::HardDenied),        // loopback
    ([169, 254, 0, 0], 16, Class::HardDenied),     // link-local / IMDS
    ([224, 0, 0, 0], 4, Class::HardDenied),        // multicast
    ([10, 0, 0, 0], 8, Class::Grantable),
    ([172, 16, 0, 0], 12, Class::Grantable),
    ([192, 168, 0, 0], 16, Class::Grantable),
    ([100, 64, 0, 0], 10, Class::Grantable), // CGNAT / Tailscale
];

fn mask(len: u8) -> u32 {
    if len == 0 {
        0
    } else {
        u32::MAX << (32 - len)
    }
}

fn oracle(v4: Ipv4Addr) -> Class {
    let a = u32::from(v4);
    POLICY
        .iter()
        .find(|(net, len, _)| a & mask(*len) == u32::from_be_bytes(*net))
        .map(|(_, _, c)| *c)
        .unwrap_or(Class::Public)
}

/// Strictest of several embedded addresses, as the guard documents.
fn strictest(classes: &[Class]) -> Class {
    if classes.contains(&Class::HardDenied) {
        Class::HardDenied
    } else if classes.contains(&Class::Grantable) {
        Class::Grantable
    } else {
        Class::Public
    }
}

fn observed(ip: IpAddr) -> Class {
    match (is_hard_denied_ip(&ip), is_public_ip(&ip)) {
        (true, true) => panic!("{ip} is both hard-denied and public"),
        (true, false) => Class::HardDenied,
        (false, true) => Class::Public,
        (false, false) => Class::Grantable,
    }
}

/// Uniform addresses rarely land in the policy ranges; bias toward each
/// range's edges and interior as well.
fn any_v4() -> impl Strategy<Value = Ipv4Addr> {
    let near_range = (0..POLICY.len(), any::<u32>(), 0u8..4).prop_map(|(i, r, pick)| {
        let (net, len, _) = POLICY[i];
        let base = u32::from_be_bytes(net);
        let size = !mask(len);
        let a = match pick {
            0 => base,
            1 => base.wrapping_sub(1),
            2 => base.wrapping_add(size).wrapping_add(1),
            _ => base | (r & size),
        };
        Ipv4Addr::from(a)
    });
    prop_oneof![any::<u32>().prop_map(Ipv4Addr::from), near_range]
}

fn v6_with_low32(prefix: [u16; 6], v4: Ipv4Addr) -> Ipv6Addr {
    let [a, b, c, d] = v4.octets();
    let p = prefix;
    Ipv6Addr::new(
        p[0],
        p[1],
        p[2],
        p[3],
        p[4],
        p[5],
        u16::from_be_bytes([a, b]),
        u16::from_be_bytes([c, d]),
    )
}

/// URL host spellings the WHATWG parser accepts for the same IPv4 address.
fn spellings(v4: Ipv4Addr) -> Vec<String> {
    let [a, b, c, d] = v4.octets();
    let n = u32::from(v4);
    vec![
        v4.to_string(),
        n.to_string(),
        format!("{n:#x}"),
        format!("{n:#X}"),
        format!("0{n:o}"),
        format!("{a:#x}.{b:#x}.{c:#x}.{d:#x}"),
        format!("0{a:o}.0{b:o}.0{c:o}.0{d:o}"),
        format!("{a}.{b}.{}", u16::from_be_bytes([c, d])),
        format!("{a}.{}", n & 0x00ff_ffff),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn ipv4_classification_matches_policy_table(v4 in any_v4()) {
        prop_assert_eq!(observed(IpAddr::V4(v4)), oracle(v4));
    }

    #[test]
    fn single_embedding_ipv6_inherits_ipv4_class(
        v4 in any_v4(),
        form in 0u8..5,
        rest in any::<[u16; 5]>(),
    ) {
        let v6 = match form {
            0 => v6_with_low32([0, 0, 0, 0, 0, 0xffff], v4), // IPv4-mapped
            1 => v6_with_low32([0, 0, 0, 0, 0xffff, 0], v4), // IPv4-translated
            2 => v6_with_low32([0x64, 0xff9b, 0, 0, 0, 0], v4), // NAT64
            3 => v6_with_low32([0x64, 0xff9b, 1, rest[0], rest[1], rest[2]], v4), // local NAT64
            _ => {
                let [a, b, c, d] = v4.octets();
                Ipv6Addr::new(
                    0x2002,
                    u16::from_be_bytes([a, b]),
                    u16::from_be_bytes([c, d]),
                    rest[0], rest[1], rest[2], rest[3], rest[4],
                ) // 6to4
            }
        };
        let _g = env_guard(); // FLY_* is read for fdaa:: only, but stay serialized
        prop_assert_eq!(observed(IpAddr::V6(v6)), oracle(v4), "{}", v6);
    }

    #[test]
    fn ipv4_compatible_ipv6_inherits_ipv4_class(v4 in any_v4()) {
        // `::` and `::1` are the IPv6 unspecified/loopback addresses, which
        // the policy hard-denies — the same class 0.0.0.0/8 has.
        let v6 = v6_with_low32([0; 6], v4);
        prop_assert_eq!(observed(IpAddr::V6(v6)), oracle(v4), "{}", v6);
    }

    #[test]
    fn teredo_takes_the_strictest_embedded_address(
        server in any_v4(),
        client in any_v4(),
        flags in any::<[u16; 2]>(),
    ) {
        let [a, b, c, d] = server.octets();
        let [w, x, y, z] = (!u32::from(client)).to_be_bytes();
        let v6 = Ipv6Addr::new(
            0x2001, 0,
            u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]),
            flags[0], flags[1],
            u16::from_be_bytes([w, x]), u16::from_be_bytes([y, z]),
        );
        prop_assert_eq!(
            observed(IpAddr::V6(v6)),
            strictest(&[oracle(server), oracle(client)]),
            "{}", v6
        );
    }

    /// Decimal/octal/hex/short-form hosts all normalize to one address, so
    /// reachability and canonical host can't depend on the spelling.
    #[test]
    fn url_spellings_of_one_ipv4_are_judged_identically(v4 in any_v4(), path in "[a-z/]{0,8}") {
        let _g = env_guard();
        prop_assume!(std::env::var_os(TEST_BYPASS_ENV).is_none());
        let class = oracle(v4);
        let dotted = v4.to_string();
        let grant = HostGrants::from_rows([(dotted.as_str(), dotted.as_str())]);
        for host in spellings(v4) {
            prop_assert_eq!(canonical_host(&host).unwrap(), dotted.clone(), "{}", host);
            let url = format!("http://{host}/{path}");
            let open = validate_url_for_ssrf(&url, &HostGrants::none());
            prop_assert_eq!(open.is_ok(), class == Class::Public, "{} -> {:?}", url, open);
            let granted = validate_url_resolving(&url, &grant);
            prop_assert_eq!(granted.is_ok(), class != Class::HardDenied, "{} -> {:?}", url, granted);
            if let Ok(addrs) = granted {
                prop_assert_eq!(addrs, vec![IpAddr::V4(v4)]);
            }
            prop_assert_eq!(classify_host(&host).unwrap(), expected_host_class(v4));
        }
    }

    /// A grant opens exactly its own `(host, ip)` pair, never a neighbour.
    #[test]
    fn grant_never_covers_a_different_address(
        granted in any_v4(),
        other in any_v4().prop_filter("non-public", |v| oracle(*v) != Class::Public),
    ) {
        prop_assume!(granted != other);
        let _g = env_guard();
        prop_assume!(std::env::var_os(TEST_BYPASS_ENV).is_none());
        let g = granted.to_string();
        let grants = HostGrants::from_rows([(g.as_str(), g.as_str()), (other.to_string().as_str(), g.as_str())]);
        let url = format!("http://{other}/");
        prop_assert!(validate_url_for_ssrf(&url, &grants).is_err(), "{}", url);
        let mapped = format!("http://[::ffff:{other}]/");
        prop_assert!(validate_url_for_ssrf(&mapped, &grants).is_err(), "{}", mapped);
    }

    #[test]
    fn canonical_host_is_idempotent_and_case_insensitive(host in "[a-zA-Z0-9]{1,10}(\\.[a-zA-Z0-9-]{1,10}){0,3}") {
        if let Ok(c) = canonical_host(&host) {
            prop_assert_eq!(canonical_host(&c).unwrap(), c.clone());
            prop_assert_eq!(canonical_host(&host.to_ascii_uppercase()).unwrap(), c);
        }
    }
}

fn expected_host_class(v4: Ipv4Addr) -> HostClass {
    match oracle(v4) {
        Class::Public => HostClass::Public,
        Class::Grantable => HostClass::Grantable(vec![IpAddr::V4(v4)]),
        Class::HardDenied => HostClass::HardDenied(IpAddr::V4(v4)),
    }
}

#![no_main]
//! SSRF guard: IP-literal URLs never pass unless public; host canonicalisation
//! is idempotent (grants are keyed on it); transition-format IPv6 spellings of
//! an IPv4 address are never classified more permissively than the address.

use libfuzzer_sys::fuzz_target;
use saturn::tools::ssrf_guard::{
    canonical_host, is_hard_denied_ip, is_public_ip, validate_url_for_ssrf, HostGrants,
};
use std::net::{IpAddr, Ipv4Addr};

fuzz_target!(|data: &[u8]| {
    if data.len() >= 4 {
        let v4 = Ipv4Addr::new(data[0], data[1], data[2], data[3]);
        for v6 in [v4.to_ipv6_mapped(), v4.to_ipv6_compatible()] {
            let (a, b) = (IpAddr::V4(v4), IpAddr::V6(v6));
            if v6.is_loopback() || v6.is_unspecified() {
                continue; // `::`/`::1` are their own addresses, not v4-compatible.
            }
            assert!(
                !is_hard_denied_ip(&a) || is_hard_denied_ip(&b),
                "{a} vs {b}"
            );
            assert!(is_public_ip(&a) || !is_public_ip(&b), "{a} vs {b}");
        }
    }

    let Ok(raw) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(host) = canonical_host(raw) {
        assert_eq!(
            canonical_host(&host).as_deref(),
            Ok(host.as_str()),
            "{raw:?}"
        );
    }
    // Only IP literals: domain hosts would hit real DNS.
    let Ok(url) = url::Url::parse(raw) else {
        return;
    };
    let ip = match url.host() {
        Some(url::Host::Ipv4(v4)) => IpAddr::V4(v4),
        Some(url::Host::Ipv6(v6)) => IpAddr::V6(v6),
        _ => return,
    };
    if validate_url_for_ssrf(raw, &HostGrants::none()).is_ok() {
        assert!(
            !is_hard_denied_ip(&ip) && is_public_ip(&ip),
            "{raw:?} -> {ip}"
        );
    }
});

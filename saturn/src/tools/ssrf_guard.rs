//! SSRF guard for outbound HTTP requests fired on behalf of agent-controlled
//! URLs.
//!
//! **Threat**: an agent points a `create_http_integration` (or watcher, or
//! `update_http_integration`, or the runtime invocation of an injected HTTP
//! tool) at a non-public address — most commonly `169.254.169.254` (cloud
//! metadata: AWS/GCP/Azure all expose IAM-equivalent credentials at this
//! address over plain HTTP). The response body is then returned verbatim into
//! the agent's context.
//!
//! **What this validates**: scheme is `http` or `https`, host resolves via DNS,
//! and every resolved A/AAAA record passes `is_public_ip`. Rejects loopback
//! (`127/8`, `::1`), RFC1918 private (`10/8`, `172.16/12`, `192.168/16`),
//! link-local (`169.254/16`, `fe80::/10`), CGNAT (`100.64/10`), multicast,
//! broadcast, unspecified, IPv6 unique-local (`fc00::/7`), and IPv4-mapped IPv6
//! that resolves to any of the above.
//!
//! **What this does NOT close**:
//! - **DNS rebinding**: this resolver runs at validate time; reqwest runs its
//!   own resolver at TCP-connect time. An attacker-controlled DNS can answer
//!   public on the first lookup and private on the second. Closing this
//!   requires a custom hyper `Connector` and is tracked as a separate spec.
//! - **Public hosts that proxy to private resources**: out of scope. The
//!   public host's misconfiguration, not Saturn's.
//! - **Outbound exfiltration to public attacker-controlled URLs**: out of
//!   scope. Agents need legitimate internet access; this guard is about reach
//!   into private spaces, not preventing outbound.
//!
//! Pair with `reqwest::redirect::Policy::none()` on the request client —
//! otherwise a 3xx from a public URL to a private destination silently bypasses
//! the up-front validation.

use std::net::IpAddr;

/// Test-only escape hatch: when `SATURN_TEST_ALLOW_LOOPBACK_SSRF` is set, skip
/// the non-public-address check so wiremock-backed integration tests can
/// exercise the happy path against `127.0.0.1`. The variable is intended
/// strictly for tests; production deployments must never set it. Saturn startup
/// emits a `WARN` log when this var is observed to make accidental
/// production use loud.
pub const TEST_BYPASS_ENV: &str = "SATURN_TEST_ALLOW_LOOPBACK_SSRF";

/// Validate that `raw` is a URL we're willing to make outbound requests to.
pub fn validate_url_for_ssrf(raw: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid URL: {}", e))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported scheme '{}'", scheme));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;

    let addrs = match resolve_host(host) {
        Ok(v) => v,
        Err(e) => return Err(format!("DNS resolution failed: {}", e)),
    };
    if addrs.is_empty() {
        return Err("DNS returned no addresses".to_string());
    }

    let allow_loopback = std::env::var_os(TEST_BYPASS_ENV).is_some();
    if !allow_loopback {
        for addr in addrs {
            if !is_public_ip(&addr) {
                return Err(format!("host resolves to non-public address {}", addr));
            }
        }
    }
    Ok(())
}

fn resolve_host(host: &str) -> std::io::Result<Vec<IpAddr>> {
    use std::net::ToSocketAddrs;
    // Port 0 is fine for address-only resolution.
    let v = (host, 0u16).to_socket_addrs()?.map(|sa| sa.ip()).collect();
    Ok(v)
}

/// True if the address is considered public (routable + not link-local /
/// loopback / private / multicast / unspecified). Conservative: anything
/// unrecognized errs on the side of "public" only when no special-purpose
/// range matches.
pub fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            // 0.0.0.0/8 — "this network" and unspecified
            if octets[0] == 0 {
                return false;
            }
            // 127.0.0.0/8 — loopback
            if v4.is_loopback() {
                return false;
            }
            // 10/8, 172.16/12, 192.168/16
            if v4.is_private() {
                return false;
            }
            // 169.254/16 — link-local (catches cloud metadata)
            if v4.is_link_local() {
                return false;
            }
            // 224.0.0.0/4 — multicast
            if v4.is_multicast() {
                return false;
            }
            // 255.255.255.255 — broadcast
            if v4.is_broadcast() {
                return false;
            }
            // 100.64/10 — CGNAT (treat as non-public to be safe)
            if octets[0] == 100 && (octets[1] & 0xc0) == 64 {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                return false;
            }
            if v6.is_unspecified() {
                return false;
            }
            if v6.is_multicast() {
                return false;
            }
            let segs = v6.segments();
            // fe80::/10 — link-local
            if (segs[0] & 0xffc0) == 0xfe80 {
                return false;
            }
            // fc00::/7 — unique local
            if (segs[0] & 0xfe00) == 0xfc00 {
                return false;
            }
            // ::ffff:0:0/96 — IPv4-mapped: re-check the embedded v4
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(&IpAddr::V4(v4));
            }
            true
        }
    }
}

/// Headers a caller is NOT allowed to set on agent-controlled outbound
/// requests. They're either credential-bearing (`Authorization`, `Cookie`) —
/// secrets belong in the encrypted credential store, where they get
/// encryption at rest and transcript redaction, not in cleartext integration
/// config — or routing-sensitive (`Host`, `Proxy-*`): the SSRF guard
/// validates the URL's host, and a divergent `Host` header re-routes the
/// request past that check on name-routed infrastructure. Comparison is
/// case-insensitive.
pub const FORBIDDEN_HEADER_PREFIXES: &[&str] = &["proxy-"];
pub const FORBIDDEN_HEADERS: &[&str] = &["authorization", "cookie", "host"];

pub fn is_forbidden_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if FORBIDDEN_HEADERS.contains(&lower.as_str()) {
        return true;
    }
    FORBIDDEN_HEADER_PREFIXES
        .iter()
        .any(|p| lower.starts_with(p))
}

/// Validate caller-supplied header names at integration create/update time.
/// Write paths reject (rather than silently strip) so a stored config never
/// carries a header the runtime would refuse to send.
pub fn validate_header_names<'a, I>(names: I) -> Result<(), String>
where
    I: IntoIterator<Item = &'a str>,
{
    for name in names {
        if is_forbidden_header(name) {
            return Err(format!(
                "Header '{}' is not allowed (Authorization/Cookie/Host/Proxy-* are reserved). \
                 Use auth_kind and the credential flow for authentication.",
                name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn forbidden_headers_rejected_case_insensitively() {
        assert!(is_forbidden_header("Authorization"));
        assert!(is_forbidden_header("AUTHORIZATION"));
        assert!(is_forbidden_header("cookie"));
        assert!(is_forbidden_header("Host"));
        assert!(is_forbidden_header("Proxy-Authorization"));
        assert!(is_forbidden_header("proxy-connection"));
        assert!(!is_forbidden_header("Content-Type"));
        assert!(!is_forbidden_header("X-Api-Key"));
        assert!(!is_forbidden_header("Accept"));
    }

    #[test]
    fn validate_header_names_names_the_offender() {
        assert!(validate_header_names(["Content-Type", "Accept"]).is_ok());
        let err = validate_header_names(["Content-Type", "Cookie"]).unwrap_err();
        assert!(
            err.contains("'Cookie'"),
            "error should name the header: {err}"
        );
    }

    #[test]
    fn ipv4_private_ranges_rejected() {
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(172, 31, 255, 255))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        // 169.254/16 — link-local + AWS/GCP/Azure metadata
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        // 100.64/10 — CGNAT
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(
            100, 127, 255, 255
        ))));
        // 0/8
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        // multicast
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1))));
        // broadcast
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(
            255, 255, 255, 255
        ))));
    }

    #[test]
    fn ipv4_public_ranges_allowed() {
        assert!(is_public_ip(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_public_ip(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        // 100.128.0.0 — just outside CGNAT (100.64/10 ends at 100.127.255.255)
        assert!(is_public_ip(&IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    }

    #[test]
    fn ipv6_private_ranges_rejected() {
        assert!(!is_public_ip(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public_ip(&IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
        // fe80::/10 link-local
        assert!(!is_public_ip(&IpAddr::V6("fe80::1".parse().unwrap())));
        assert!(!is_public_ip(&IpAddr::V6("febf::1".parse().unwrap())));
        // fc00::/7 unique-local
        assert!(!is_public_ip(&IpAddr::V6("fc00::1".parse().unwrap())));
        assert!(!is_public_ip(&IpAddr::V6("fd00::1".parse().unwrap())));
        // multicast ff00::/8
        assert!(!is_public_ip(&IpAddr::V6("ff02::1".parse().unwrap())));
    }

    #[test]
    fn ipv4_mapped_ipv6_inherits_v4_classification() {
        // ::ffff:127.0.0.1 — loopback through v4-mapped form
        assert!(!is_public_ip(&IpAddr::V6("::ffff:7f00:1".parse().unwrap())));
        // ::ffff:169.254.169.254 — cloud metadata through v4-mapped form
        assert!(!is_public_ip(&IpAddr::V6(
            "::ffff:a9fe:a9fe".parse().unwrap()
        )));
        // ::ffff:8.8.8.8 — public through v4-mapped form
        assert!(is_public_ip(&IpAddr::V6("::ffff:808:808".parse().unwrap())));
    }

    #[test]
    fn ipv6_public_address_allowed() {
        // 2001:db8::/32 is documentation prefix but not specifically denied;
        // pick a plausibly-public address.
        assert!(is_public_ip(&IpAddr::V6(
            "2606:4700:4700::1111".parse().unwrap()
        )));
    }

    #[test]
    fn validate_rejects_non_http_schemes() {
        assert!(validate_url_for_ssrf("file:///etc/passwd").is_err());
        assert!(validate_url_for_ssrf("ftp://example.com/").is_err());
        assert!(validate_url_for_ssrf("javascript:alert(1)").is_err());
        // gopher://, dict://, etc. would also be blocked — the family is wide.
    }

    #[test]
    fn validate_rejects_malformed_url() {
        assert!(validate_url_for_ssrf("not a url").is_err());
        assert!(validate_url_for_ssrf("").is_err());
        assert!(validate_url_for_ssrf("http://").is_err());
    }

    // Note: tests that exercise `validate_url_for_ssrf` with bypass-OFF
    // behavior live inside `rejection_paths_and_bypass_round_trip` below.
    // They can't be standalone `#[test]`s because the bypass env var is
    // process-global and the round-trip test toggles it; parallel
    // execution would let the bypass leak into a rejection assertion's
    // run window and silently turn it green.

    /// Combined rejection + bypass test, run serially. Lives in a single
    /// `#[test]` because the bypass env var is process-global; if we split
    /// the rejection assertions across multiple tests, Rust's default
    /// parallel test execution can race: one test sets the var, others run
    /// concurrently and observe the bypass, their rejection assertions
    /// silently turn green for the wrong reason. Single serial test = no
    /// race, no flaky pass.
    #[test]
    fn rejection_paths_and_bypass_round_trip() {
        // SAFETY: env mutation in tests. Guard with a process-local mutex
        // in case another test binary somehow runs in the same process
        // (cargo test runs each tests/*.rs as a separate process, but
        // unit tests inside the same lib binary share the process).
        static SERIALIZE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = SERIALIZE.lock().unwrap();

        // Ensure bypass is OFF for the rejection assertions.
        unsafe {
            std::env::remove_var(TEST_BYPASS_ENV);
        }

        // AWS / GCP / Azure metadata.
        let err = validate_url_for_ssrf("http://169.254.169.254/latest/meta-data/")
            .expect_err("AWS metadata URL must be rejected");
        assert!(
            err.contains("169.254.169.254") || err.contains("non-public"),
            "metadata URL error should explain rejection: {}",
            err
        );
        // Loopback.
        assert!(validate_url_for_ssrf("http://127.0.0.1:3000/api/v1/agents").is_err());
        // RFC1918.
        assert!(validate_url_for_ssrf("http://10.0.0.1/").is_err());
        assert!(validate_url_for_ssrf("http://192.168.1.1/").is_err());

        // Non-decimal IPv4 forms — historical SSRF bypass class. Each
        // must reject (via IP-classification, parse-rejection, or DNS
        // failure; the uniform Err outcome is what matters).
        assert!(
            validate_url_for_ssrf("http://0/").is_err(),
            "short-form `0` (→0.0.0.0) must be rejected"
        );
        assert!(
            validate_url_for_ssrf("http://0x7f.0.0.1/").is_err(),
            "hex IPv4 `0x7f.0.0.1` must not reach 127.0.0.1"
        );
        assert!(
            validate_url_for_ssrf("http://2130706433/").is_err(),
            "decimal-integer IPv4 `2130706433` must not reach 127.0.0.1"
        );
        assert!(
            validate_url_for_ssrf("http://0177.0.0.1/").is_err(),
            "octal IPv4 `0177.0.0.1` must not reach 127.0.0.1"
        );

        // IPv6 bracketed literals — currently rejected via DNS-failure
        // path. Locking the rejection so a future refactor to
        // `parsed.host()` (which would yield a parsed IpAddr for these)
        // doesn't silently open a bypass past the IP-classification.
        assert!(
            validate_url_for_ssrf("http://[::1]/").is_err(),
            "IPv6 loopback literal must be rejected"
        );
        assert!(
            validate_url_for_ssrf("http://[::ffff:7f00:1]/").is_err(),
            "IPv4-mapped IPv6 loopback literal must be rejected"
        );
        assert!(
            validate_url_for_ssrf("http://[::ffff:a9fe:a9fe]/").is_err(),
            "IPv4-mapped IPv6 cloud-metadata literal must be rejected"
        );
        assert!(
            validate_url_for_ssrf("http://[fe80::1]/").is_err(),
            "IPv6 link-local literal must be rejected"
        );

        // Trailing-dot DNS form. `url::Url::parse` preserves it;
        // `getaddrinfo` resolves identically to the no-dot form. The
        // per-address loop must catch.
        assert!(
            validate_url_for_ssrf("http://169.254.169.254./latest/meta-data/").is_err(),
            "trailing-dot form of cloud metadata must be rejected"
        );

        // Now flip the bypass on and confirm loopback passes (the hatch
        // existing wiremock-backed integration tests rely on).
        unsafe {
            std::env::set_var(TEST_BYPASS_ENV, "1");
        }
        let bypassed = validate_url_for_ssrf("http://127.0.0.1:9999/");
        assert!(
            bypassed.is_ok(),
            "bypass env var should let loopback through: {:?}",
            bypassed
        );

        // Restore cleared state for any subsequent tests.
        unsafe {
            std::env::remove_var(TEST_BYPASS_ENV);
        }
    }
}

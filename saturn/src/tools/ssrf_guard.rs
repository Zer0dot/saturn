//! SSRF guard for outbound HTTP requests to agent-controlled URLs: rejects
//! non-http(s) schemes and any resolved address that's loopback, RFC1918,
//! link-local (incl. cloud metadata), CGNAT, multicast, broadcast, ULA, etc.
//!
//! Private addresses split two ways. Loopback and cloud-metadata addresses are
//! *hard-denied*: no approval path exists, because loopback is Saturn's own
//! control plane and metadata hands out cloud credentials. The rest (RFC1918,
//! CGNAT/Tailscale, ULA) are *grantable* — reachable only for an agent the user
//! explicitly approved for that `(host, ip)` pair via `request_private_host`.
//!
//! Out of scope: public-host-proxies-to-private. Must pair with
//! `reqwest::redirect::Policy::none()` — redirects to private hosts bypass this.

use std::net::IpAddr;

/// Test-only bypass for the non-public-address check (wiremock tests hit
/// `127.0.0.1`). Never set in production — startup logs a WARN if observed.
pub const TEST_BYPASS_ENV: &str = "SATURN_TEST_ALLOW_LOOPBACK_SSRF";

/// Addresses an agent may reach despite being non-public, as approved
/// `(host, ip)` pairs. Empty = public addresses only.
#[derive(Debug, Clone, Default)]
pub struct HostGrants(Vec<(String, IpAddr)>);

impl HostGrants {
    /// No grants — the pre-approval policy (public addresses only).
    pub fn none() -> Self {
        Self(Vec::new())
    }

    /// Builds from persisted `(host, ip)` rows, skipping unparseable ips so one
    /// corrupt row can't widen or void the rest of the set.
    pub fn from_rows<I, H, P>(rows: I) -> Self
    where
        I: IntoIterator<Item = (H, P)>,
        H: AsRef<str>,
        P: AsRef<str>,
    {
        Self(
            rows.into_iter()
                .filter_map(|(host, ip)| {
                    ip.as_ref()
                        .parse::<IpAddr>()
                        .ok()
                        .map(|ip| (host.as_ref().to_ascii_lowercase(), ip))
                })
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Both host and ip must match: a grant for `nas.local` doesn't cover the
    /// same name re-resolving to a different private address.
    fn allows(&self, host: &str, ip: &IpAddr) -> bool {
        let host = host.to_ascii_lowercase();
        self.0.iter().any(|(h, i)| h == &host && i == ip)
    }
}

/// Grants approved for `agent_id`. A DB error yields an empty set — the guard
/// then refuses private addresses, so failure closes rather than opens.
pub async fn agent_host_grants(pool: &sqlx::SqlitePool, agent_id: &str) -> HostGrants {
    match crate::db::get_agent_host_grants(pool, agent_id).await {
        Ok(rows) => HostGrants::from_rows(rows.into_iter().map(|g| (g.host, g.ip))),
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, "failed to load host grants: {e}");
            HostGrants::none()
        }
    }
}

/// How a host's resolved addresses rate against the guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostClass {
    /// Every resolved address is public — reachable with no approval.
    Public,
    /// Non-public but approvable; carries every address needing a grant.
    Grantable(Vec<IpAddr>),
    /// At least one address is never approvable (loopback / cloud metadata).
    HardDenied(IpAddr),
}

/// Validate `raw`, returning the exact addresses that passed. Callers that go
/// on to issue the request MUST pin the connection to these (see
/// `pin_resolution`): the guard resolves, then reqwest resolves again, and a
/// hostile DNS server answering differently between the two would otherwise
/// land the request on an address that was never checked.
pub fn validate_url_resolving(raw: &str, grants: &HostGrants) -> Result<Vec<IpAddr>, String> {
    let parsed = url::Url::parse(raw).map_err(|e| format!("invalid URL: {}", e))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported scheme '{}'", scheme));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_string())?;

    let addrs = match resolve_url_host(&parsed) {
        Ok(v) => v,
        Err(e) => return Err(format!("DNS resolution failed: {}", e)),
    };
    if addrs.is_empty() {
        return Err("DNS returned no addresses".to_string());
    }
    // Single resolution feeds both the check and the pin — re-resolving here
    // would reintroduce the gap this function exists to close.
    check_addrs(host, &addrs, grants)?;
    Ok(addrs)
}

/// Applies the validated addresses to a client builder so the connection can
/// only land on an address the guard actually checked.
pub fn pin_resolution(
    builder: reqwest::ClientBuilder,
    raw: &str,
    addrs: &[IpAddr],
) -> reqwest::ClientBuilder {
    let Ok(parsed) = url::Url::parse(raw) else {
        return builder;
    };
    let Some(host) = parsed.host_str() else {
        return builder;
    };
    // Strip the brackets `host_str` adds to IPv6 — reqwest keys on the bare
    // host it will look up, which is the unbracketed form.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port = parsed.port_or_known_default().unwrap_or(80);
    let socket_addrs: Vec<std::net::SocketAddr> = addrs
        .iter()
        .map(|ip| std::net::SocketAddr::new(*ip, port))
        .collect();
    builder.resolve_to_addrs(host, &socket_addrs)
}

/// Validate that `raw` is a URL we're willing to make outbound requests to,
/// honoring the calling agent's approved host grants. Write-time paths use
/// this; request-issuing paths want `validate_url_resolving` + `pin_resolution`.
pub fn validate_url_for_ssrf(raw: &str, grants: &HostGrants) -> Result<(), String> {
    validate_url_resolving(raw, grants).map(|_| ())
}

/// Runs a blocking DNS-backed guard check off the async runtime's workers.
async fn off_runtime<T, F>(check: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(check)
        .await
        .map_err(|_| "URL resolution failed".to_string())?
}

/// [`validate_url_for_ssrf`] for async callers.
pub async fn validate_url_for_ssrf_async(raw: &str, grants: &HostGrants) -> Result<(), String> {
    let (raw, grants) = (raw.to_string(), grants.clone());
    off_runtime(move || validate_url_for_ssrf(&raw, &grants)).await
}

/// [`validate_url_resolving`] for async callers.
pub async fn validate_url_resolving_async(
    raw: &str,
    grants: &HostGrants,
) -> Result<Vec<IpAddr>, String> {
    let (raw, grants) = (raw.to_string(), grants.clone());
    off_runtime(move || validate_url_resolving(&raw, &grants)).await
}

/// [`classify_host`] for async callers.
pub async fn classify_host_async(host: &str) -> Result<HostClass, String> {
    let host = host.to_string();
    off_runtime(move || classify_host(&host)).await
}

/// The address policy itself, over an already-resolved set.
fn check_addrs(host: &str, addrs: &[IpAddr], grants: &HostGrants) -> Result<(), String> {
    if std::env::var_os(TEST_BYPASS_ENV).is_some() {
        return Ok(());
    }
    for addr in addrs {
        // Hard-deny runs first and unconditionally: `is_public_ip` defaults
        // unrecognized addresses to public, so checking it first would let an
        // embedded-IPv4 form skip the deny set entirely.
        if is_hard_denied_ip(addr) {
            return Err(format!(
                "host resolves to {} — loopback and cloud-metadata addresses are never reachable",
                addr
            ));
        }
        if is_public_ip(addr) {
            continue;
        }
        if !grants.allows(host, addr) {
            return Err(format!(
                "host resolves to private address {} — no approval on record. Use \
                 request_private_host to ask the user to approve '{}'.",
                addr, host
            ));
        }
    }
    Ok(())
}

/// The host form both the guard and the approval flow key grants on: whatever
/// `url` produces after IDNA/punycode normalization. A grant stored under the
/// raw Unicode name the agent typed would never match at request time.
pub fn canonical_host(host: &str) -> Result<String, String> {
    // A bare IPv6 literal has to be bracketed before it can parse as a URL
    // host — `fd00::1` would otherwise read `:1` as a port.
    let bracketed;
    let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        bracketed = format!("[{host}]");
        bracketed.as_str()
    } else {
        host
    };
    let parsed =
        url::Url::parse(&format!("http://{host}/")).map_err(|e| format!("invalid host: {}", e))?;
    parsed
        .host_str()
        .map(|h| h.to_ascii_lowercase())
        .ok_or_else(|| "invalid host".to_string())
}

/// Resolve `host` and rate it for the approval flow. `Err` on DNS failure.
pub fn classify_host(host: &str) -> Result<HostClass, String> {
    let parsed =
        url::Url::parse(&format!("http://{host}/")).map_err(|e| format!("invalid host: {}", e))?;
    let addrs = resolve_url_host(&parsed).map_err(|e| format!("DNS resolution failed: {}", e))?;
    if addrs.is_empty() {
        return Err("DNS returned no addresses".to_string());
    }
    if let Some(denied) = addrs.iter().find(|a| is_hard_denied_ip(a)) {
        return Ok(HostClass::HardDenied(*denied));
    }
    let private: Vec<IpAddr> = addrs.into_iter().filter(|a| !is_public_ip(a)).collect();
    if private.is_empty() {
        Ok(HostClass::Public)
    } else {
        Ok(HostClass::Grantable(private))
    }
}

/// Addresses `url`'s host stands for. IP literals are taken from the parsed
/// host rather than the raw string: `host_str` brackets IPv6, which
/// `to_socket_addrs` rejects outright — routing those through DNS would make
/// every IPv6 literal unreachable instead of classified.
fn resolve_url_host(url: &url::Url) -> std::io::Result<Vec<IpAddr>> {
    use std::net::ToSocketAddrs;
    match url.host() {
        Some(url::Host::Ipv4(v4)) => Ok(vec![IpAddr::V4(v4)]),
        Some(url::Host::Ipv6(v6)) => Ok(vec![IpAddr::V6(v6)]),
        // Port 0 is fine for address-only resolution.
        Some(url::Host::Domain(d)) => Ok((d, 0u16).to_socket_addrs()?.map(|sa| sa.ip()).collect()),
        None => Ok(Vec::new()),
    }
}

/// Every IPv4 address `v6` can stand in for. `to_ipv4_mapped` only decodes
/// `::ffff:0:0/96`; the other transition formats return `None` there and would
/// otherwise fall through classification as opaque (default-public) addresses.
/// A DNS64 resolver synthesizing `64:ff9b::a9fe:a9fe` from an IMDS A record is
/// the live case. Returns every candidate — classification takes the strictest.
fn embedded_ipv4s(v6: &std::net::Ipv6Addr) -> Vec<std::net::Ipv4Addr> {
    use std::net::Ipv4Addr;
    let s = v6.segments();
    let mut out = Vec::new();
    let low32 = |s: &[u16; 8]| Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32);

    // ::ffff:0:0/96 IPv4-mapped, and ::/96 IPv4-compatible (deprecated).
    // `::` and `::1` are their own thing — is_unspecified/is_loopback cover them.
    if let Some(v4) = v6.to_ipv4_mapped() {
        out.push(v4);
    } else if s[..6] == [0, 0, 0, 0, 0, 0] && !(s[6] == 0 && s[7] <= 1) {
        out.push(low32(&s));
    }
    // ::ffff:0:0:0/96 IPv4-translated (RFC 2765).
    if s[..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        out.push(low32(&s));
    }
    // 64:ff9b::/96 well-known NAT64, and 64:ff9b:1::/48 local-use (RFC 8215).
    if s[0] == 0x0064 && s[1] == 0xff9b && (s[2..6] == [0, 0, 0, 0] || s[2] == 1) {
        out.push(low32(&s));
    }
    // 2002::/16 6to4 — embedded v4 sits in segments 1..3.
    if s[0] == 0x2002 {
        out.push(Ipv4Addr::from(((s[1] as u32) << 16) | s[2] as u32));
    }
    // 2001::/32 Teredo — server v4 at 1..3, client v4 in the last 32 bits
    // stored bitwise-inverted.
    if s[0] == 0x2001 && s[1] == 0 {
        out.push(Ipv4Addr::from(((s[2] as u32) << 16) | s[3] as u32));
        out.push(Ipv4Addr::from(!(((s[6] as u32) << 16) | s[7] as u32)));
    }
    out
}

/// Whether this process is a Fly Machine, so `fdaa::/16` means the 6PN fleet
/// rather than a self-hoster's own randomly-numbered ULA prefix.
pub(crate) fn running_on_fly() -> bool {
    std::env::var_os("FLY_APP_NAME").is_some() || std::env::var_os("FLY_ALLOC_ID").is_some()
}

/// True if `ip` may never be reached, approval or not: loopback (Saturn's own
/// API, and the host's loopback under the self-host microVM), the cloud
/// metadata endpoints that vend credentials to any local caller, and the Fly
/// 6PN range carrying the hosted tenant fleet.
pub fn is_hard_denied_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_link_local() // 169.254/16 — AWS/GCP/Azure IMDS + ECS
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || o[0] == 0
                // Metadata endpoints outside link-local: Alibaba (inside
                // grantable CGNAT), Oracle, and the Azure WireServer — the
                // last two sit in otherwise-public ranges.
                || o == [100, 100, 100, 200]
                || o == [192, 0, 0, 192]
                || o == [168, 63, 129, 16]
        }
        IpAddr::V6(v6) => {
            if embedded_ipv4s(v6)
                .iter()
                .any(|v4| is_hard_denied_ip(&IpAddr::V4(*v4)))
            {
                return true;
            }
            let segs = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                // fd00:ec2::254 — AWS IMDS over v6, inside grantable ULA.
                || segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
                // fdaa::/16 — Fly 6PN: sibling tenants and the identity DB.
                // Only on Fly: ULA prefixes are random, so ~1/256 self-hosted
                // LANs would otherwise be permanently un-grantable.
                || (segs[0] == 0xfdaa && running_on_fly())
        }
    }
}

/// True if `ip` is public (not loopback/private/link-local/multicast/
/// unspecified/CGNAT/ULA). Unrecognized addresses default to public.
pub fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(o[0] == 0
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64/10 CGNAT
                // Metadata in public space: callers hard-deny these first, but
                // "public" must never describe an address we refuse to reach.
                || o == [192, 0, 0, 192]
                || o == [168, 63, 129, 16])
        }
        IpAddr::V6(v6) => {
            // Must decode the same transition formats as `is_hard_denied_ip`,
            // or a private v4 in NAT64/6to4 spelling skips the approval gate.
            let embedded = embedded_ipv4s(v6);
            if !embedded.is_empty() {
                return embedded.iter().all(|v4| is_public_ip(&IpAddr::V4(*v4)));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || (first & 0xfe00) == 0xfc00) // fc00::/7 unique local
        }
    }
}

/// Forbidden on agent outbound requests: credential-bearing (Authorization/
/// Cookie) and routing-sensitive (Host/Proxy-* — a divergent Host header can
/// route past the SSRF check). Case-insensitive.
pub fn is_forbidden_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["authorization", "cookie", "host"].contains(&lower.as_str()) || lower.starts_with("proxy-")
}

/// Validate header names at integration create/update time; rejects (not
/// strips) so stored config never carries a header the runtime would refuse.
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
#[path = "ssrf_guard_props.rs"]
mod props;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// One lock for every test that mutates process env. Must be module-level:
    /// a `static` inside each fn body is a *separate* mutex per function and
    /// serializes nothing, letting the bypass-env test race siblings that
    /// assert rejection.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Takes `ENV_LOCK`, ignoring poisoning so one failing test doesn't cascade.
    pub(crate) fn env_guard() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `env_guard` with the loopback bypass cleared.
    fn no_bypass() -> std::sync::MutexGuard<'static, ()> {
        let guard = env_guard();
        // SAFETY: env mutation; ENV_LOCK serializes every env-touching test.
        unsafe {
            std::env::remove_var(TEST_BYPASS_ENV);
        }
        guard
    }

    #[test]
    fn async_wrappers_apply_the_same_policy() {
        let _g = no_bypass();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let none = HostGrants::none();
            let metadata = "http://169.254.169.254/latest/meta-data/";
            assert_eq!(
                validate_url_for_ssrf_async(metadata, &none).await,
                validate_url_for_ssrf(metadata, &none)
            );
            assert!(validate_url_for_ssrf_async(metadata, &none).await.is_err());
            let public = "http://93.184.216.34/";
            assert_eq!(
                validate_url_resolving_async(public, &none).await.unwrap(),
                vec!["93.184.216.34".parse::<IpAddr>().unwrap()]
            );
            assert_eq!(
                classify_host_async("10.0.0.1").await.unwrap(),
                HostClass::Grantable(vec!["10.0.0.1".parse().unwrap()])
            );
        });
    }

    #[test]
    fn forbidden_headers_rejected_case_insensitively() {
        for (name, forbidden) in [
            ("Authorization", true),
            ("AUTHORIZATION", true),
            ("cookie", true),
            ("Host", true),
            ("Proxy-Authorization", true),
            ("proxy-connection", true),
            ("Content-Type", false),
            ("X-Api-Key", false),
            ("Accept", false),
        ] {
            assert_eq!(is_forbidden_header(name), forbidden, "{name}");
        }
        assert!(validate_header_names(["Content-Type", "Accept"]).is_ok());
        let err = validate_header_names(["Content-Type", "Cookie"]).unwrap_err();
        assert!(
            err.contains("'Cookie'"),
            "error should name the header: {err}"
        );
    }

    /// Embedded-IPv4 spellings of loopback and metadata. A DNS64 resolver
    /// synthesizing `64:ff9b::a9fe:a9fe` from an IMDS A record is the live case.
    const SMUGGLED_DENIED: [&str; 7] = [
        "::7f00:1",             // IPv4-compatible ::127.0.0.1
        "::a9fe:a9fe",          // IPv4-compatible ::169.254.169.254
        "::ffff:0:7f00:1",      // IPv4-translated
        "64:ff9b::a9fe:a9fe",   // NAT64 well-known prefix
        "64:ff9b:1::a9fe:a9fe", // NAT64 local-use prefix
        "2002:7f00:1::",        // 6to4 127.0.0.1
        "2002:a9fe:a9fe::",     // 6to4 169.254.169.254
    ];

    #[test]
    fn public_classification() {
        let private = [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254", // link-local + AWS/GCP/Azure metadata
            "100.64.0.1",      // CGNAT
            "100.127.255.255",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fe80::1",
            "febf::1",
            "fc00::1",
            "fd00::1",
            "ff02::1",
            "::ffff:7f00:1",    // v4-mapped loopback
            "::ffff:a9fe:a9fe", // v4-mapped metadata
            // Teredo, client v4 inverted = 122.254.169.254
            "2001:0:0:0:0:0:8501:5601",
        ];
        let public = [
            "8.8.8.8",
            "1.1.1.1",
            "100.128.0.1", // just outside 100.64/10
            "::ffff:808:808",
            "2606:4700:4700::1111",
        ];
        // `is_public_ip` defaults to true, so every smuggled form must be
        // asserted *not public*, not merely "denied or public".
        let rows = private.iter().chain(&SMUGGLED_DENIED).map(|ip| (ip, false));
        for (ip, expected) in rows.chain(public.iter().map(|ip| (ip, true))) {
            assert_eq!(is_public_ip(&ip.parse().unwrap()), expected, "{ip}");
        }
    }

    #[test]
    fn hard_denied_covers_loopback_and_metadata_only() {
        let denied = [
            "127.0.0.1",
            "169.254.169.254",
            "169.254.170.2",
            "100.100.100.200",
            "::1",
            "fd00:ec2::254",
            "fe80::1",
            "::ffff:7f00:1",
            // Oracle and the Azure WireServer sit in otherwise-public ranges.
            "192.0.0.192",
            "168.63.129.16",
        ];
        for ip in denied.iter().chain(&SMUGGLED_DENIED) {
            assert!(
                is_hard_denied_ip(&ip.parse().unwrap()),
                "{ip} must be blocked"
            );
        }
        // Private but approvable, so NOT hard-denied.
        for ip in [
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "fd00::1",
        ] {
            assert!(
                !is_hard_denied_ip(&ip.parse().unwrap()),
                "{ip} must stay approvable"
            );
            assert!(!is_public_ip(&ip.parse().unwrap()), "{ip} is not public");
        }
    }

    /// Every rejection path of `validate_url_for_ssrf`, with the grants each
    /// URL is checked against. `Err("")` accepts any rejection reason.
    #[test]
    fn url_validation_rejects_and_grants() {
        let _g = no_bypass();
        let pair = [("10.0.0.5", "10.0.0.5")];
        type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], Result<(), &'a str>);
        let cases: [Case; 32] = [
            ("file:///etc/passwd", &[], Err("")),
            ("ftp://example.com/", &[], Err("")),
            ("javascript:alert(1)", &[], Err("")),
            ("not a url", &[], Err("")),
            ("", &[], Err("")),
            ("http://", &[], Err("")),
            (
                "http://169.254.169.254/latest/meta-data/",
                &[],
                Err("169.254.169.254"),
            ),
            ("http://127.0.0.1:3000/api/v1/agents", &[], Err("")),
            ("http://10.0.0.1/", &[], Err("")),
            ("http://192.168.1.1/", &[], Err("")),
            // Non-decimal IPv4 forms are a known SSRF bypass class.
            ("http://0/", &[], Err("")),
            ("http://0x7f.0.0.1/", &[], Err("")),
            ("http://2130706433/", &[], Err("")),
            ("http://0177.0.0.1/", &[], Err("")),
            // IPv6 literals are classified, not routed through DNS.
            ("http://[::1]/", &[], Err("never reachable")),
            ("http://[::ffff:7f00:1]/", &[], Err("")),
            ("http://[::ffff:a9fe:a9fe]/", &[], Err("")),
            ("http://[fe80::1]/", &[], Err("")),
            ("http://[fd00::1]/", &[], Err("")),
            // getaddrinfo refuses the trailing-dot metadata literal.
            ("http://169.254.169.254./latest/meta-data/", &[], Err("")),
            ("http://10.0.0.5/status", &pair, Ok(())),
            ("http://10.0.0.6/status", &pair, Err("")),
            ("http://192.168.1.1/", &pair, Err("")),
            // Grants key on (host, ip): another name or address never matches.
            ("http://10.0.0.5/", &[("nas.internal", "10.0.0.5")], Err("")),
            (
                "http://10.0.0.5/",
                &[("10.0.0.5", "10.9.9.9")],
                Err("no approval on record"),
            ),
            // Hard-denied addresses ignore even a forged grant.
            (
                "http://127.0.0.1:3000/api/v1/agents",
                &[("127.0.0.1", "127.0.0.1")],
                Err("never reachable"),
            ),
            (
                "http://169.254.169.254/latest/meta-data/",
                &[("169.254.169.254", "169.254.169.254")],
                Err("never reachable"),
            ),
            (
                "http://100.100.100.200/latest/meta-data/",
                &[("100.100.100.200", "100.100.100.200")],
                Err("never reachable"),
            ),
            // A private IPv4 in IPv6 clothing still needs a grant.
            (
                "http://[64:ff9b::a00:1]/",
                &[],
                Err("no approval on record"),
            ),
            ("http://[2002:a00:1::]/", &[], Err("no approval on record")),
            ("http://[::a00:1]/", &[], Err("no approval on record")),
            (
                "http://[64:ff9b::c0a8:101]/",
                &[],
                Err("no approval on record"),
            ),
        ];
        for (url, rows, expected) in cases {
            let got = validate_url_for_ssrf(url, &HostGrants::from_rows(rows.iter().copied()));
            match expected {
                Ok(()) => assert!(got.is_ok(), "{url} must be reachable: {got:?}"),
                Err(needle) => {
                    let err = got.expect_err(url);
                    assert!(err.contains(needle), "{url}: {err}");
                }
            }
        }

        // A corrupt ip column drops that row without voiding the valid one.
        let mixed = HostGrants::from_rows([("10.0.0.5", "not-an-ip"), ("10.0.0.7", "10.0.0.7")]);
        assert!(validate_url_for_ssrf("http://10.0.0.5/", &mixed).is_err());
        assert!(validate_url_for_ssrf("http://10.0.0.7/", &mixed).is_ok());
        // An approved ULA literal is reachable under its canonical host.
        let host = canonical_host("[fd00::1]").unwrap();
        let granted = HostGrants::from_rows([(host.as_str(), "fd00::1")]);
        assert!(validate_url_for_ssrf("http://[fd00::1]/", &granted).is_ok());

        // SAFETY: env mutation under ENV_LOCK; wiremock tests rely on this bypass.
        unsafe {
            std::env::set_var(TEST_BYPASS_ENV, "1");
        }
        let bypassed = validate_url_for_ssrf("http://127.0.0.1:9999/", &HostGrants::none());
        unsafe {
            std::env::remove_var(TEST_BYPASS_ENV);
        }
        assert!(
            bypassed.is_ok(),
            "bypass should let loopback through: {bypassed:?}"
        );
    }

    /// ULA prefixes are randomly numbered, so hard-denying fdaa::/16 off Fly
    /// would permanently break ~1/256 of self-hosted LANs.
    #[test]
    fn fly_6pn_is_denied_only_on_fly() {
        let _g = env_guard();
        let addr: IpAddr = "fdaa:0:1::3".parse().unwrap();
        // SAFETY: env mutation; ENV_LOCK serializes every env-touching test.
        unsafe {
            std::env::remove_var("FLY_APP_NAME");
            std::env::remove_var("FLY_ALLOC_ID");
        }
        assert!(!is_hard_denied_ip(&addr), "off Fly, fdaa::/16 is grantable");
        unsafe {
            std::env::set_var("FLY_APP_NAME", "tenant-app");
        }
        let on_fly = is_hard_denied_ip(&addr);
        unsafe {
            std::env::remove_var("FLY_APP_NAME");
        }
        assert!(on_fly, "on Fly, fdaa::/16 is the tenant fleet");
    }

    /// Anything hard-denied must also read as non-public, or callers that
    /// check public-first would skip the deny set.
    #[test]
    fn hard_denied_addresses_are_never_also_public() {
        let mut cases: Vec<IpAddr> = [
            "127.0.0.1",
            "169.254.169.254",
            "169.254.170.2",
            "100.100.100.200",
            "192.0.0.192",
            "168.63.129.16",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "fe80::1",
            "fd00:ec2::254",
        ]
        .iter()
        .map(|ip| ip.parse().unwrap())
        .collect();
        for v4 in [
            "127.0.0.1",
            "169.254.169.254",
            "192.0.0.192",
            "168.63.129.16",
        ] {
            let [a, b, c, d] = v4.parse::<Ipv4Addr>().unwrap().octets();
            let (hi, lo) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
            for s in [
                format!("::{hi:x}:{lo:x}"),
                format!("::ffff:0:{hi:x}:{lo:x}"),
                format!("64:ff9b::{hi:x}:{lo:x}"),
                format!("2002:{hi:x}:{lo:x}::"),
            ] {
                cases.push(s.parse().unwrap());
            }
        }
        for ip in cases {
            assert!(
                !(is_hard_denied_ip(&ip) && is_public_ip(&ip)),
                "{ip} is hard-denied but still reads as public"
            );
        }
    }

    #[test]
    fn classify_host_rates_literals() {
        assert_eq!(classify_host("8.8.8.8").unwrap(), HostClass::Public);
        assert_eq!(
            classify_host("10.0.0.5").unwrap(),
            HostClass::Grantable(vec!["10.0.0.5".parse().unwrap()])
        );
        assert_eq!(
            classify_host("169.254.169.254").unwrap(),
            HostClass::HardDenied("169.254.169.254".parse().unwrap())
        );
    }
}

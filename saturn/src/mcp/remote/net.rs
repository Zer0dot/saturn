//! Outbound policy for remote MCP traffic: every hostname a request resolves
//! goes through [`GuardResolver`], and every URL is pre-checked by
//! [`check_url`] because IP-literal hosts never reach a resolver.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest013 as reqwest;

use crate::tools::ssrf_guard;
use crate::transport_error::{self, NonPublicAddress};

/// A request that got no usable answer, by the step that failed.
#[derive(Debug, thiserror::Error)]
#[error("request failed ({0})")]
pub struct RequestFailed(pub(super) &'static str);

impl From<reqwest::Error> for RequestFailed {
    fn from(error: reqwest::Error) -> Self {
        Self(transport_error::label_013(&error))
    }
}

/// Which addresses a remote integration's traffic may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    /// Loopback is reachable only for a server configured on loopback.
    pub loopback: bool,
}

impl Reach {
    /// The reach implied by the configured MCP server URL.
    pub fn for_server(url: &url::Url) -> Self {
        let loopback = match url.host() {
            Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        Self { loopback }
    }

    fn allows(self, ip: &IpAddr) -> bool {
        let canonical = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(*ip),
            _ => *ip,
        };
        if self.loopback && canonical.is_loopback() {
            return true;
        }
        !ssrf_guard::is_hard_denied_ip(&canonical) && ssrf_guard::is_public_ip(&canonical)
    }
}

/// Scheme, credentials and IP-literal policy for one outbound URL; https is
/// required unless loopback is in reach and the host is loopback.
pub fn check_url(raw: &str, reach: Reach) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|e| format!("invalid URL {raw:?}: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with embedded credentials are not allowed".into());
    }
    let literal = match url.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => None,
        None => return Err(format!("URL {raw:?} has no host")),
    };
    let loopback_host = Reach::for_server(&url).loopback;
    match url.scheme() {
        "https" => {}
        "http" if reach.loopback && loopback_host => {}
        "http" => return Err(format!("{raw:?} must use https")),
        other => return Err(format!("unsupported scheme '{other}'")),
    }
    if let Some(ip) = literal {
        if !reach.allows(&ip) {
            return Err(format!("{ip} is not a public address"));
        }
    }
    Ok(url)
}

/// Resolver that drops the whole answer when any address is out of reach,
/// so a rebinding DNS server cannot steer a connection inward.
struct GuardResolver(Reach);

impl Resolve for GuardResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let reach = self.0;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let lookup = host.clone();
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((lookup.as_str(), 0))
                .await?
                .collect();
            if addrs.is_empty() {
                return Err(format!("{host}: no addresses").into());
            }
            if let Some(bad) = addrs.iter().find(|a| !reach.allows(&a.ip())) {
                let ip = bad.ip();
                return Err(NonPublicAddress { host, ip }.into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// HTTP client for one remote integration's OAuth requests: guarded DNS, no
/// proxies, no redirects, bounded connect and read time.
pub fn client(reach: Reach) -> Result<reqwest::Client, String> {
    client_with(reach, READ_TIMEOUT)
}

/// [`client`] with its own read timeout; a body that stays silent this long
/// is dropped.
pub fn client_with(reach: Reach, read_timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(GuardResolver(reach)))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(read_timeout)
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))
}

/// Largest single JSON-RPC message or SSE event a remote server may send.
pub const MAX_MESSAGE_BYTES: usize = 16 << 20;
/// OAuth responses that send nothing for this long are dropped.
pub const READ_TIMEOUT: Duration = Duration::from_secs(120);
/// The standalone GET event stream may idle this long before reconnecting.
pub const IDLE_STREAM_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn too_large(cap: usize) -> String {
    format!("response exceeds {cap} bytes")
}

/// Reads a whole body, refusing anything past `cap`.
pub async fn capped_bytes(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err(too_large(cap));
    }
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| RequestFailed::from(e).to_string())?
    {
        if out.len() + chunk.len() > cap {
            return Err(too_large(cap));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Bytes since the last SSE event boundary (a blank line ending in CR, LF
/// or CRLF).
#[derive(Default)]
struct EventCap {
    since_boundary: usize,
    at_line_start: bool,
    last: u8,
    done: bool,
}

impl EventCap {
    fn feed(&mut self, chunk: &[u8]) {
        for &b in chunk {
            let crlf_tail = b == b'\n' && self.last == b'\r';
            self.last = b;
            if crlf_tail {
                continue;
            }
            self.since_boundary += 1;
            if b == b'\r' || b == b'\n' {
                if self.at_line_start {
                    self.since_boundary = 0;
                }
                self.at_line_start = true;
            } else {
                self.at_line_start = false;
            }
        }
    }
}

/// The body as a byte stream that fails once one SSE event outgrows `cap`.
pub fn capped_event_stream(
    response: reqwest::Response,
    cap: usize,
) -> impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + 'static {
    use futures::StreamExt;
    response
        .bytes_stream()
        .scan(EventCap::default(), move |st, item| {
            if st.done {
                return futures::future::ready(None);
            }
            let out = match item {
                Ok(chunk) => {
                    st.feed(&chunk);
                    if st.since_boundary > cap {
                        st.done = true;
                        Err(std::io::Error::other(too_large(cap)))
                    } else {
                        Ok(chunk)
                    }
                }
                Err(e) => {
                    st.done = true;
                    Err(std::io::Error::other(RequestFailed::from(e)))
                }
            };
            futures::future::ready(Some(out))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{closed_port, hangs_up};

    const PUBLIC: Reach = Reach { loopback: false };
    const LOCAL: Reach = Reach { loopback: true };

    #[test]
    fn non_loopback_servers_never_reach_private_or_metadata_literals() {
        for raw in [
            "https://127.0.0.1/mcp",
            "https://10.0.0.5/token",
            "https://169.254.169.254/latest",
            "https://[::1]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://192.168.1.1/x",
        ] {
            assert!(check_url(raw, PUBLIC).is_err(), "{raw}");
        }
        assert!(check_url("https://93.184.215.14/mcp", PUBLIC).is_ok());
    }

    #[test]
    fn https_is_required_except_for_loopback_servers() {
        assert!(check_url("http://mcp.example.com/mcp", PUBLIC).is_err());
        assert!(check_url("http://mcp.example.com/mcp", LOCAL).is_err());
        assert!(check_url("http://127.0.0.1:9/mcp", LOCAL).is_ok());
        assert!(check_url("http://localhost:9/mcp", LOCAL).is_ok());
        assert!(check_url("ftp://mcp.example.com/", PUBLIC).is_err());
        assert!(check_url("https://u:p@mcp.example.com/", PUBLIC).is_err());
    }

    #[test]
    fn loopback_reach_still_refuses_metadata_and_private_ranges() {
        assert!(check_url("http://169.254.169.254/", LOCAL).is_err());
        assert!(check_url("https://10.1.2.3/", LOCAL).is_err());
    }

    #[tokio::test]
    async fn the_resolver_refuses_hostnames_that_land_on_loopback() {
        let client = client(PUBLIC).unwrap();
        let err = client
            .get("http://localhost:9/")
            .send()
            .await
            .expect_err("guarded resolver must refuse");
        assert_eq!(RequestFailed::from(err).0, "non_public_address");
    }

    #[tokio::test]
    async fn failed_requests_name_the_step_and_nothing_else() {
        let (_closed, refused) = closed_port();
        let plain = wiremock::MockServer::start().await;
        let late = wiremock::ResponseTemplate::new(200).set_delay(Duration::from_secs(60));
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(late)
            .mount(&plain)
            .await;
        // A label past 63 bytes fails to resolve without a DNS query.
        let unresolvable = format!("http://{}.invalid", "a".repeat(64));
        let https = |base: String| base.replace("http:", "https:");
        // The timer also runs during a handshake: only one row may be short.
        let client = client_with(LOCAL, READ_TIMEOUT).unwrap();
        let hasty = client_with(LOCAL, Duration::from_millis(300)).unwrap();
        for (base, class) in [
            (refused, "connection_refused"),
            (unresolvable, "dns"),
            (https(plain.uri()), "tls"),
            (plain.uri(), "timeout"),
            (https(hangs_up(b"").await), "tls_closed"),
            (hangs_up(b"").await, "connection_closed"),
            (hangs_up(b"garbage\r\n\r\n").await, "not_http"),
        ] {
            let client = if class == "timeout" { &hasty } else { &client };
            let sent = client.get(format!("{base}/s3cret?key=s3cret")).send().await;
            let error = RequestFailed::from(sent.unwrap_err()).to_string();
            assert_eq!(error, format!("request failed ({class})"), "{base}");
        }
        let cut_short = b"HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\n{";
        let response = client.get(hangs_up(cut_short).await).send().await.unwrap();
        let error = capped_bytes(response, 999).await.unwrap_err();
        assert_eq!(error, "request failed (body)");
    }

    #[test]
    fn sse_event_boundaries_reset_the_cap_for_every_line_ending() {
        for blank in ["\n\n", "\r\r", "\r\n\r\n"] {
            let mut cap = EventCap::default();
            cap.feed(format!("data: hello{blank}").as_bytes());
            assert_eq!(cap.since_boundary, 0, "{blank:?}");
            cap.feed(b"data: a\r\ndata: b");
            assert_eq!(cap.since_boundary, 15, "{blank:?}");
        }
        let mut split = EventCap::default();
        split.feed(b"data: x\r");
        split.feed(b"\n\r");
        split.feed(b"\n");
        assert_eq!(split.since_boundary, 0);
    }
}

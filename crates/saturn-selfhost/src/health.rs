//! Port availability + guest health polling.
//!
//! No HTTP-client dependency: a `/health` check is one plaintext GET, so we do
//! it over a raw TCP socket. Keeps the binary lean and the check synchronous.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// The address actually reachable for `bind`: itself when concrete, or the
/// loopback address when `bind` is unspecified (`0.0.0.0` accepts connections
/// on every interface but is not itself a connectable destination).
pub fn probe_addr(bind: Ipv4Addr) -> Ipv4Addr {
    if bind.is_unspecified() {
        Ipv4Addr::LOCALHOST
    } else {
        bind
    }
}

/// Outcome of probing whether a host can listen on `bind:port` right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortProbe {
    /// Nothing is listening; safe to forward.
    Free,
    /// Another process already holds it.
    Busy,
    /// `bind` isn't an address this host currently has (typo, or an
    /// interface — e.g. a tailnet IP — that isn't up yet).
    Unassignable,
    /// Binding needs a privilege this process lacks (a port below 1024).
    Privileged,
}

/// Probe `bind:port` before boot so a taken port (e.g. a running `dx serve`)
/// or an address this host doesn't have gives a clear, actionable message
/// instead of a VM that boots and then can't forward. Bind-and-drop is the
/// probe; the two failure modes are told apart by `AddrNotAvailable`, which
/// `TcpListener::bind` returns only for an address the host lacks.
/// `AddrNotAvailable` = the host lacks the address; `PermissionDenied` = a
/// privileged port; anything else is a live listener.
fn probe_from(err: &std::io::Error) -> PortProbe {
    match err.kind() {
        std::io::ErrorKind::AddrNotAvailable => PortProbe::Unassignable,
        std::io::ErrorKind::PermissionDenied => PortProbe::Privileged,
        _ => PortProbe::Busy,
    }
}

pub fn port_in_use(bind: Ipv4Addr, port: u16) -> PortProbe {
    match TcpListener::bind((bind, port)) {
        Ok(_) => PortProbe::Free,
        Err(e) => probe_from(&e),
    }
}

/// One `GET path` against `bind` (or its probe address); true iff the status
/// line is `200`.
pub fn is_healthy(bind: Ipv4Addr, port: u16, path: &str) -> bool {
    let addr = SocketAddr::new(IpAddr::V4(probe_addr(bind)), port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let req = format!("GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    let Ok(n) = stream.read(&mut buf) else {
        return false;
    };
    // Status line: "HTTP/1.x 200 ...". Match the code token, not a substring, so
    // a "200" appearing elsewhere can't cause a false positive.
    let head = String::from_utf8_lossy(&buf[..n]);
    head.split_whitespace().nth(1) == Some("200")
}

/// Poll `path` until healthy or `timeout` elapses. Returns whether it came up.
pub fn wait_healthy(
    bind: Ipv4Addr,
    port: u16,
    path: &str,
    timeout: Duration,
    interval: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_healthy(bind, port, path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_in_use_detects_a_bound_port() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(
            port_in_use(Ipv4Addr::LOCALHOST, port),
            PortProbe::Busy,
            "a held port reads as busy"
        );
        drop(listener);
        // Can't assert the freed port is now free without a race; the positive
        // case is the load-bearing one (don't boot onto a busy port).
    }

    #[test]
    fn port_in_use_reports_free_on_an_unheld_port() {
        // Port 0 = "any free ephemeral port": deterministic, unlike binding
        // then dropping a port that a parallel test can grab in between.
        assert_eq!(port_in_use(Ipv4Addr::LOCALHOST, 0), PortProbe::Free);
    }

    #[test]
    fn probe_classifies_privileged_ports_apart_from_busy_ones() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            probe_from(&Error::from(ErrorKind::PermissionDenied)),
            PortProbe::Privileged
        );
        assert_eq!(
            probe_from(&Error::from(ErrorKind::AddrNotAvailable)),
            PortProbe::Unassignable
        );
        assert_eq!(
            probe_from(&Error::from(ErrorKind::AddrInUse)),
            PortProbe::Busy
        );
    }
    #[test]
    fn port_in_use_reports_unassignable_for_an_address_the_host_lacks() {
        // TEST-NET-1 (RFC 5737): reserved for documentation, never assigned to
        // a real host interface, so bind must fail with AddrNotAvailable. A
        // high port avoids EACCES on a privileged one racing AddrNotAvailable.
        assert_eq!(
            port_in_use(Ipv4Addr::new(192, 0, 2, 1), 45_999),
            PortProbe::Unassignable
        );
    }

    #[test]
    fn probe_addr_resolves_unspecified_to_loopback() {
        assert_eq!(probe_addr(Ipv4Addr::UNSPECIFIED), Ipv4Addr::LOCALHOST);
        assert_eq!(probe_addr(Ipv4Addr::LOCALHOST), Ipv4Addr::LOCALHOST);
        let addr = Ipv4Addr::new(100, 64, 0, 5);
        assert_eq!(probe_addr(addr), addr, "a concrete bind is used verbatim");
    }

    #[test]
    fn is_healthy_true_on_200_false_on_500() {
        for (code, expect) in [("200 OK", true), ("500 Internal Server Error", false)] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let body = format!("HTTP/1.0 {code}\r\nContent-Length: 0\r\n\r\n");
            let h = std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut scratch = [0u8; 256];
                    let _ = s.read(&mut scratch);
                    let _ = s.write_all(body.as_bytes());
                }
            });
            assert_eq!(
                is_healthy(Ipv4Addr::LOCALHOST, port, "/health"),
                expect,
                "code {code}"
            );
            let _ = h.join();
        }
    }

    #[test]
    fn is_healthy_false_when_nothing_listens() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // nothing listening on this port now
        assert!(!is_healthy(Ipv4Addr::LOCALHOST, port, "/health"));
    }

    #[test]
    fn is_healthy_probes_loopback_when_bind_is_unspecified() {
        // 0.0.0.0 is not a connectable destination; the probe must fall back
        // to 127.0.0.1, where the guest's forward actually answers.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut scratch = [0u8; 256];
                let _ = s.read(&mut scratch);
                let _ = s.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        assert!(is_healthy(Ipv4Addr::UNSPECIFIED, port, "/health"));
        let _ = h.join();
    }
}

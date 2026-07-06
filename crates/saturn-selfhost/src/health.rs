//! Port availability + guest health polling.
//!
//! No HTTP-client dependency: a `/health` check is one plaintext GET, so we do
//! it over a raw TCP socket. Keeps the binary lean and the check synchronous.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// Whether `port` on loopback is already taken — checked before boot so a busy
/// port (e.g. a running `dx serve`) gives a clear message instead of a VM that
/// boots and then can't forward. Bind-and-drop is the probe.
pub fn port_in_use(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_err()
}

/// One `GET path` over loopback; true iff the status line is `200`.
pub fn is_healthy(port: u16, path: &str) -> bool {
    let addr = ("127.0.0.1", port);
    let Ok(mut stream) = TcpStream::connect_timeout(&std_addr(addr), Duration::from_millis(500))
    else {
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
pub fn wait_healthy(port: u16, path: &str, timeout: Duration, interval: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if is_healthy(port, path) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(interval);
    }
}

fn std_addr(addr: (&str, u16)) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_in_use_detects_a_bound_port() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_in_use(port), "a held port reads as in-use");
        drop(listener);
        // Can't assert the freed port is now free without a race; the positive
        // case is the load-bearing one (don't boot onto a busy port).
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
            assert_eq!(is_healthy(port, "/health"), expect, "code {code}");
            let _ = h.join();
        }
    }

    #[test]
    fn is_healthy_false_when_nothing_listens() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener); // nothing listening on this port now
        assert!(!is_healthy(port, "/health"));
    }
}

//! Fixed labels for failed HTTP calls. A label never holds a URL, a key or
//! provider text, so it is safe to log and to show.

use std::error::Error;
use std::io;
use std::net::IpAddr;

/// A guarded resolver's refusal of a host with an address out of reach.
#[derive(Debug, thiserror::Error)]
#[error("{host} resolves to non-public {ip}")]
pub(crate) struct NonPublicAddress {
    pub host: String,
    pub ip: IpAddr,
}

/// One body for both linked reqwest versions, whose errors share no trait.
macro_rules! label {
    ($error:expr) => {{
        let error = $error;
        if error.is_timeout() {
            "timeout"
        } else if error.is_builder() {
            "invalid_request"
        } else if error.is_body() || error.is_decode() {
            "body"
        } else {
            step(error, error.is_connect())
        }
    }};
}

/// The step that failed. Unknown causes fall back to `connect` or `send`.
pub(crate) fn label(error: &reqwest::Error) -> &'static str {
    label!(error)
}

/// [`label`] for the other reqwest version.
pub(crate) fn label_013(error: &reqwest013::Error) -> &'static str {
    label!(error)
}

fn step(error: &dyn Error, connecting: bool) -> &'static str {
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(label) = cause_label(cause, connecting) {
            return label;
        }
        // `source()` of a wrapping io::Error skips the error it wraps.
        source = match cause.downcast_ref().and_then(io::Error::get_ref) {
            Some(wrapped) => Some(wrapped),
            None => cause.source(),
        };
    }
    if connecting {
        "connect"
    } else {
        "send"
    }
}

fn cause_label(cause: &(dyn Error + 'static), connecting: bool) -> Option<&'static str> {
    use io::ErrorKind as Io;
    // hyper-util's connect error is private; this is its whole text.
    if connecting && cause.to_string() == "dns error" {
        let mut causes = std::iter::successors(cause.source(), |&by| by.source());
        let refused = causes.any(|by| by.is::<NonPublicAddress>());
        return Some(if refused { "non_public_address" } else { "dns" });
    }
    if let Some(error) = cause.downcast_ref::<hyper::Error>() {
        return if error.is_parse() {
            Some("not_http")
        } else {
            error.is_incomplete_message().then_some("connection_closed")
        };
    }
    match cause.downcast_ref::<io::Error>()?.kind() {
        Io::ConnectionRefused => Some("connection_refused"),
        Io::NetworkUnreachable | Io::HostUnreachable => Some("unreachable"),
        // TCP is up by then, so the peer cut the TLS handshake short.
        Io::ConnectionReset | Io::ConnectionAborted | Io::BrokenPipe | Io::UnexpectedEof => {
            Some(if connecting {
                "tls_closed"
            } else {
                "connection_closed"
            })
        }
        // A rejected certificate or a peer that does not speak TLS.
        Io::InvalidData if connecting => Some("tls"),
        _ => None,
    }
}

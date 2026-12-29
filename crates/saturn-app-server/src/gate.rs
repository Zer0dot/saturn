//! Who may open the socket: the runtime of this canvas decides, through the
//! gates of its HTTP API (login, membership, same origin, operator authority).

use std::time::Duration;

use axum::body::Body;
use axum::http::uri::InvalidUri;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;

const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Gate {
    http: Client<HttpConnector, Body>,
    me: Uri,
    pub answer_timeout: Duration,
}

impl Gate {
    /// `api` is the runtime's API base, such as `http://127.0.0.1:3000/api/v1`.
    pub fn new(api: &str) -> Result<Self, InvalidUri> {
        Ok(Self {
            http: Client::builder(TokioExecutor::new())
                .set_host(false)
                .build_http(),
            me: format!("{api}/me").parse()?,
            answer_timeout: ANSWER_TIMEOUT,
        })
    }

    /// Fails with the runtime's own refusal, or 503 when it does not answer.
    pub async fn check(&self, handshake: &HeaderMap) -> Result<(), StatusCode> {
        // The runtime relays such a host to an app, whose answer decides nothing.
        if handshake.get_all("host").iter().any(names_an_app) {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut request = Request::new(Body::empty());
        *request.uri_mut() = self.me.clone();
        for (name, value) in handshake {
            let name_str = name.as_str();
            if matches!(name_str, "cookie" | "origin" | "host")
                || name_str.starts_with("sec-fetch-")
                || name_str.starts_with("x-saturn-")
            {
                request.headers_mut().append(name.clone(), value.clone());
            }
        }
        let answer = tokio::time::timeout(self.answer_timeout, self.http.request(request));
        match answer.await {
            Ok(Ok(reply)) if reply.status() == StatusCode::OK => Ok(()),
            Ok(Ok(reply)) if reply.status().is_client_error() => Err(reply.status()),
            _ => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }
}

/// Whether `host` (with or without a port) is a `*.localhost` app origin.
fn names_an_app(host: &HeaderValue) -> bool {
    let host = String::from_utf8_lossy(host.as_bytes()).to_ascii_lowercase();
    let name = host.split(':').next().unwrap_or_default();
    name.strip_suffix('.')
        .unwrap_or(name)
        .ends_with(".localhost")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_subdomains_of_localhost_name_an_app() {
        for (host, app) in [
            ("app-1.localhost", true),
            ("app-1.localhost:9000", true),
            ("APP-1.LocalHost:9000", true),
            ("app-1.localhost.", true),
            ("app-1.localhost.:9000", true),
            ("localhost:9000", false),
            ("localhost.:9000", false),
            ("notlocalhost", false),
            ("app.localhost.example", false),
            ("127.0.0.1:9000", false),
            ("[::1]:9000", false),
        ] {
            assert_eq!(names_an_app(&HeaderValue::from_static(host)), app, "{host}");
        }
    }
}

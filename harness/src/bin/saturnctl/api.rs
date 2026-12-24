use anyhow::{bail, Context, Result};
use saturn_harness::render;
use serde_json::Value;
use std::time::Duration;

pub(super) struct Api {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Api {
    pub(super) fn new(base: String, cookie: String) -> Self {
        // hyper may reuse a pooled connection still busy with an SSE stream.
        let http = reqwest::Client::builder().pool_max_idle_per_host(0);
        Self {
            http: http.build().expect("the HTTP client builds"),
            base,
            cookie,
        }
    }

    pub(super) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .header("Cookie", &self.cookie)
            // The runtime refuses any mutation without its own origin.
            .header("Origin", &self.base)
    }

    pub(super) async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let mut req = self.request(method.clone(), path);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("{method} {path}"))?;
        Self::decode(resp, &method, path).await
    }

    async fn decode(
        resp: reqwest::Response,
        method: &reqwest::Method,
        path: &str,
    ) -> Result<Value> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .with_context(|| format!("reading {path} → {status}"))?;
        if !status.is_success() {
            bail!("{method} {path} → {status}: {}", render::clip(&text, 300));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .with_context(|| format!("{path} returned non-JSON: {}", render::clip(&text, 200)))
    }

    pub(super) async fn get(&self, path: &str) -> Result<Value> {
        self.call(reqwest::Method::GET, path, None).await
    }

    async fn inbox_size(&self, id: &str) -> Result<usize> {
        let path = format!("/api/v1/agents/{id}/inbox");
        let resp = self
            .request(reqwest::Method::GET, &path)
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        // An agent may disappear between listing and polling.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(0);
        }
        let inbox = Self::decode(resp, &reqwest::Method::GET, &path).await?;
        Ok(inbox
            .as_array()
            .with_context(|| format!("{path} did not return an array"))?
            .len())
    }

    pub(super) async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }

    pub(super) async fn agents(&self) -> Result<Vec<Value>> {
        let Value::Array(agents) = self.get("/api/v1/agents").await? else {
            bail!("/api/v1/agents did not return an array");
        };
        Ok(agents)
    }

    /// Resolve a full id, then an exact title, then an unambiguous id prefix.
    /// Exact beats prefix so a real title is never shadowed by an unrelated
    /// id that happens to share its opening characters.
    pub(super) async fn resolve_agent(&self, needle: &str) -> Result<String> {
        let agents = self.agents().await?;
        let mut titled = Vec::new();
        let mut prefixes = Vec::new();
        for agent in &agents {
            let id = agent["id"].as_str().context("missing agent id")?;
            if id == needle {
                return Ok(id.to_owned());
            }
            if agent["title"].as_str() == Some(needle) {
                titled.push(id);
            } else if id.starts_with(needle) {
                prefixes.push(id);
            }
        }
        let matches = if titled.is_empty() { prefixes } else { titled };
        match matches.as_slice() {
            [id] => Ok((*id).to_owned()),
            [] => bail!("no agent matching {needle:?}"),
            _ => bail!(
                "{needle:?} matches {} agents — use a full id",
                matches.len()
            ),
        }
    }

    async fn quiet(&self, agents: &[Value]) -> Result<bool> {
        let mut idle = Vec::new();
        for agent in agents {
            match agent["status"].as_str() {
                Some("executing" | "reconnecting") => return Ok(false),
                Some("errored") => continue,
                Some("idle" | "terminated") => idle.push(
                    agent["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("missing agent id")?,
                ),
                _ => bail!("missing or unknown agent status"),
            }
        }
        let mut quiet = true;
        for id in idle {
            quiet &= self.inbox_size(id).await? == 0;
        }
        Ok(quiet)
    }

    /// Settle after `stable` polls with nothing executing or pending (a fresh
    /// message is pending pre-dispatch). Errored agents count as settled: their
    /// batch is never redispatched, so counting them would hang every `say`.
    pub(super) async fn wait_quiet(&self, timeout: Duration, stable_polls: u32) -> Result<bool> {
        self.wait_quiet_with_agents(timeout, stable_polls)
            .await
            .map(|(quiet, _)| quiet)
    }

    pub(super) async fn wait_quiet_with_agents(
        &self,
        timeout: Duration,
        stable_polls: u32,
    ) -> Result<(bool, Option<Vec<Value>>)> {
        let mut last_agents = None;
        let quiet: Result<bool> = tokio::time::timeout(timeout, async {
            let mut stable = 0;
            loop {
                let agents = last_agents.insert(self.agents().await?);
                if self.quiet(agents).await? {
                    stable += 1;
                    if stable >= stable_polls {
                        return Ok(true);
                    }
                } else {
                    stable = 0;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or(Ok(false));
        Ok((quiet?, last_agents))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::serve::ListenerExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn every_request_opens_its_own_connection() {
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let listener = listener.tap_io(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let app = axum::Router::new().fallback(|| async { "{}" });
        tokio::spawn(async move { axum::serve(listener, app).await });
        let api = Api::new(base, String::new());
        for _ in 0..3 {
            api.get("/health").await.unwrap();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
    }
}

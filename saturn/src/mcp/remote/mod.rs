//! Remote MCP servers over Streamable HTTP, authenticated by OAuth 2.1 or a
//! static bearer token. One connection per integration, like stdio servers;
//! a 401 the grant cannot recover from parks the row in
//! `needs_authorization` until the user authorizes in the UI. Failed
//! connects retry with backoff while the row stays in `error`.

pub mod net;
pub mod oauth;
pub mod url_secret;
pub mod waiters;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use axum::http::{HeaderName, HeaderValue};
use futures::stream::BoxStream;
use futures::StreamExt;
use reqwest013 as reqwest;
use rmcp::model::{ClientJsonRpcMessage, JsonRpcMessage, ServerJsonRpcMessage, Tool as McpTool};
use rmcp::transport::streamable_http_client::{
    SseError, StreamableHttpClient, StreamableHttpClientTransportConfig, StreamableHttpError,
    StreamableHttpPostResponse,
};
use rmcp::transport::StreamableHttpClientTransport;
use serde::Deserialize as _;
use sqlx::SqlitePool;
use tracing::{info, warn};

use self::net::RequestFailed;
use super::spawn::McpHandle;
use super::{status, McpError, McpSupervisor};
use crate::credentials::CredentialKey;
use crate::db;
use crate::events::{IntegrationActor, SystemEvent};
use crate::tools::Args as _;

/// Credential env name a bearer-token remote integration stores its token under.
pub const BEARER_ENV: &str = "MCP_BEARER_TOKEN";

/// How a remote server authenticates.
#[derive(Clone)]
pub enum RemoteAuthMode {
    /// Anonymous until the user completes an OAuth grant.
    OAuth,
    /// Guided setup must not mistake a public tool catalog for a grant.
    RequiredOAuth,
    Bearer(String),
}

/// Start-up parameters for one remote MCP server.
#[derive(Clone)]
pub struct RemoteSpec {
    pub integration_id: String,
    /// Stored URL; may carry `{credential:NAME}` placeholders.
    pub url: String,
    pub auth: RemoteAuthMode,
    pub credential_key: CredentialKey,
    /// Values for the URL's placeholders, keyed by name.
    pub url_secrets: HashMap<String, String>,
}

/// True when the integration row is a remote (Streamable HTTP) server.
pub fn is_remote(row: &db::Integration) -> bool {
    row.config.opt_str("server_kind") == Some("http")
}

pub fn is_oauth_remote(row: &db::Integration) -> bool {
    row.kind == "mcp" && is_remote(row) && row.config.opt_str("auth") != Some("bearer")
}

pub(crate) fn needs_authorization(row: &db::Integration) -> bool {
    is_oauth_remote(row) && row.config.opt_str("status") == Some(status::NEEDS_AUTHORIZATION)
}

/// The spec a stored remote row starts from; bearer rows decrypt their token.
pub async fn spec_from_row(
    pool: &SqlitePool,
    key: &CredentialKey,
    row: &db::Integration,
) -> Result<RemoteSpec, McpError> {
    let url = row
        .config
        .opt_str("server_target")
        .filter(|u| !u.is_empty())
        .ok_or_else(|| McpError::Handshake("remote integration has no URL".into()))?
        .to_string();
    let bearer = row.config.opt_str("auth") == Some("bearer");
    let placeholders = url_secret::names(&url).map_err(McpError::Handshake)?;
    let mut env = if bearer || !placeholders.is_empty() {
        super::build_mcp_env_from_credentials(pool, key, &row.id).await?
    } else {
        HashMap::new()
    };
    let auth = if bearer {
        let token = env
            .remove(BEARER_ENV)
            .ok_or_else(|| McpError::Handshake("bearer token not collected yet".into()))?;
        RemoteAuthMode::Bearer(token)
    } else if row.config["oauth_guide"].is_object() {
        RemoteAuthMode::RequiredOAuth
    } else {
        RemoteAuthMode::OAuth
    };
    env.retain(|name, _| placeholders.contains(name));
    Ok(RemoteSpec {
        integration_id: row.id.clone(),
        url,
        auth,
        credential_key: key.clone(),
        url_secrets: env,
    })
}

enum Auth {
    Anonymous,
    Bearer(String),
    Grant(oauth::Grant),
}

/// Streamable HTTP client that injects the integration's token, refreshes an
/// OAuth grant once on 401, caps every message, and records when only the
/// user can fix auth.
#[derive(Clone)]
pub(super) struct RemoteClient {
    http: reqwest::Client,
    stream_http: reqwest::Client,
    auth: Arc<Auth>,
    needs_auth: Arc<AtomicBool>,
    url_secrets: Arc<HashMap<String, String>>,
    /// The tokens sent last, the newest at the end: an answer may repeat one
    /// that a refresh has replaced since.
    sent: Arc<std::sync::Mutex<Vec<String>>>,
}

/// How many replaced tokens stay known.
const MAX_SENT: usize = 8;

type HttpError = StreamableHttpError<RequestFailed>;
type EventStream = BoxStream<'static, Result<sse_stream::Sse, SseError>>;

const SESSION_HEADER: &str = "Mcp-Session-Id";
const ACCEPT_BOTH: &str = "text/event-stream, application/json";
const MAX_ERROR_BODY: usize = 4096;

fn unauthorized(e: &HttpError) -> bool {
    match e {
        StreamableHttpError::AuthRequired(_) => true,
        StreamableHttpError::UnexpectedServerResponse(msg) => msg.starts_with("HTTP 401"),
        _ => false,
    }
}

fn unsent(error: reqwest::Error) -> HttpError {
    StreamableHttpError::Client(error.into())
}

fn server_error(msg: impl Into<String>) -> HttpError {
    StreamableHttpError::UnexpectedServerResponse(msg.into().into())
}

fn request_id(message: &ClientJsonRpcMessage) -> Option<serde_json::Value> {
    match message {
        JsonRpcMessage::Request(request) => serde_json::to_value(&request.id).ok(),
        _ => None,
    }
}

fn content_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .map(|ct| String::from_utf8_lossy(ct.as_bytes()).to_string())
}

fn is_type(ct: Option<&str>, mime: &str) -> bool {
    ct.is_some_and(|ct| ct.starts_with(mime))
}

/// The response's SSE events, size-capped. An oversized event on a POST
/// stream answers `request_id` with an error so the caller is not left
/// waiting for a reply that will never come.
fn event_stream(response: reqwest::Response, request_id: Option<serde_json::Value>) -> EventStream {
    let events = sse_stream::SseStream::from_bytes_stream(net::capped_event_stream(
        response,
        net::MAX_MESSAGE_BYTES,
    ));
    events
        .scan(false, move |ended, item| {
            if *ended {
                return futures::future::ready(None);
            }
            let item = match (item, &request_id) {
                (Err(e), Some(id)) if e.to_string().contains("exceeds") => {
                    *ended = true;
                    let error = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32603, "message": format!("MCP server {e}")},
                    });
                    Ok(sse_stream::Sse {
                        event: None,
                        data: Some(error.to_string()),
                        id: None,
                        retry: None,
                    })
                }
                (item, _) => item,
            };
            futures::future::ready(Some(item))
        })
        .boxed()
}

impl RemoteClient {
    fn flag(&self) {
        if !matches!(*self.auth, Auth::Bearer(_)) {
            self.needs_auth.store(true, Ordering::SeqCst);
        }
    }

    async fn token(&self) -> Result<Option<String>, HttpError> {
        match &*self.auth {
            Auth::Anonymous => Ok(None),
            Auth::Bearer(token) => Ok(Some(token.clone())),
            Auth::Grant(grant) => match grant.access_token().await {
                Ok(token) => Ok(Some(token)),
                Err(oauth::GrantError::Reauthorize) => {
                    self.flag();
                    Err(server_error("HTTP 401: authorization required"))
                }
                Err(oauth::GrantError::Transient(msg)) => Err(server_error(msg)),
            },
        }
    }

    fn remember(&self, token: &str) {
        let mut sent = self.sent.lock().unwrap_or_else(|p| p.into_inner());
        sent.retain(|known| known != token);
        sent.push(token.to_owned());
        let old = sent.len().saturating_sub(MAX_SENT);
        sent.drain(..old);
    }

    /// Every secret of the integration, the tokens it sent included, under
    /// names that no URL placeholder can have.
    pub(super) async fn secrets(&self) -> HashMap<String, String> {
        let mut secrets = HashMap::clone(&self.url_secrets);
        if let Auth::Grant(grant) = &*self.auth {
            let stored = grant.secrets().await.into_iter();
            secrets.extend(stored.map(|(name, value)| (name.to_owned(), value)));
        }
        let sent = self.sent.lock().unwrap_or_else(|p| p.into_inner());
        for (age, token) in sent.iter().rev().enumerate() {
            let name = match age {
                0 => "sent token".to_owned(),
                age => format!("sent token -{age}"),
            };
            secrets.insert(name, token.clone());
        }
        secrets
    }

    /// A fresh token after `rejected` drew a 401, or `None` (flagging when
    /// only the user can help).
    async fn recover(&self, rejected: Option<&str>) -> Option<String> {
        match (&*self.auth, rejected) {
            (Auth::Grant(grant), Some(rejected)) => match grant.refresh_after(rejected).await {
                Ok(token) => Some(token),
                Err(oauth::GrantError::Reauthorize) => {
                    self.flag();
                    None
                }
                Err(oauth::GrantError::Transient(_)) => None,
            },
            (Auth::Bearer(_), _) => None,
            _ => {
                self.flag();
                None
            }
        }
    }

    /// Runs `attempt` with the current token and, after a 401, once more
    /// with a recovered one; a second 401 flags the grant.
    async fn with_auth<T, F>(&self, attempt: impl Fn(Option<String>) -> F) -> Result<T, HttpError>
    where
        F: std::future::Future<Output = Result<T, HttpError>>,
    {
        let token = self.token().await?;
        match attempt(token.clone()).await {
            Err(e) if unauthorized(&e) => match self.recover(token.as_deref()).await {
                Some(fresh) => {
                    let retry = attempt(Some(fresh)).await;
                    if matches!(&retry, Err(e) if unauthorized(e)) {
                        self.flag();
                    }
                    retry
                }
                None => Err(e),
            },
            other => other,
        }
    }

    fn request(
        &self,
        builder: reqwest::RequestBuilder,
        token: Option<&str>,
        headers: &HashMap<HeaderName, HeaderValue>,
    ) -> reqwest::RequestBuilder {
        let mut builder = builder;
        for (name, value) in headers {
            builder = builder.header(name.clone(), value.clone());
        }
        match token {
            Some(token) => {
                self.remember(token);
                builder.bearer_auth(token)
            }
            None => builder,
        }
    }

    async fn post_once(
        &self,
        uri: &str,
        message: &ClientJsonRpcMessage,
        session_id: Option<&str>,
        token: Option<&str>,
        headers: &HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let mut builder = self.request(
            self.http
                .post(uri)
                .header(reqwest::header::ACCEPT, ACCEPT_BOTH),
            token,
            headers,
        );
        if let Some(session) = session_id {
            builder = builder.header(SESSION_HEADER, session);
        }
        let response = builder.json(message).send().await.map_err(unsent)?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(server_error("HTTP 401"));
        }
        if matches!(
            status,
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::NO_CONTENT
        ) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == reqwest::StatusCode::NOT_FOUND && session_id.is_some() {
            return Err(StreamableHttpError::SessionExpired);
        }
        let ct = content_type(&response);
        let session = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if !status.is_success() {
            let body = net::capped_bytes(response, MAX_ERROR_BODY)
                .await
                .unwrap_or_default();
            // A server may answer with the request it got.
            let secrets = self.secrets().await;
            let text = match serde_json::from_slice(&body) {
                Ok(json) => {
                    let json = url_secret::redact_json(json, &secrets);
                    let message = is_type(ct.as_deref(), "application/json")
                        .then(|| ServerJsonRpcMessage::deserialize(&json).ok());
                    if let Some(message @ JsonRpcMessage::Error(_)) = message.flatten() {
                        return Ok(StreamableHttpPostResponse::Json(message, session));
                    }
                    // As text, for a number can be a secret, too.
                    url_secret::redact(&json.to_string(), &secrets)
                }
                Err(_) => url_secret::redact(&String::from_utf8_lossy(&body), &secrets),
            };
            return Err(server_error(format!("HTTP {status}: {text}")));
        }
        if is_type(ct.as_deref(), "text/event-stream") {
            return Ok(StreamableHttpPostResponse::Sse(
                event_stream(response, request_id(message)),
                session,
            ));
        }
        if is_type(ct.as_deref(), "application/json") {
            let body = net::capped_bytes(response, net::MAX_MESSAGE_BYTES)
                .await
                .map_err(server_error)?;
            return Ok(
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(message) => StreamableHttpPostResponse::Json(message, session),
                    Err(_) => StreamableHttpPostResponse::Accepted,
                },
            );
        }
        Err(StreamableHttpError::UnexpectedContentType(ct))
    }

    async fn get_once(
        &self,
        uri: &str,
        session_id: &str,
        last_event_id: Option<&str>,
        token: Option<&str>,
        headers: &HashMap<HeaderName, HeaderValue>,
    ) -> Result<EventStream, HttpError> {
        let mut builder = self.request(
            self.stream_http
                .get(uri)
                .header(reqwest::header::ACCEPT, ACCEPT_BOTH)
                .header(SESSION_HEADER, session_id),
            token,
            headers,
        );
        if let Some(last) = last_event_id {
            builder = builder.header("Last-Event-ID", last);
        }
        let response = builder.send().await.map_err(unsent)?;
        let status = response.status();
        if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if !status.is_success() {
            return Err(server_error(format!("HTTP {}", status.as_u16())));
        }
        let ct = content_type(&response);
        if !is_type(ct.as_deref(), "text/event-stream")
            && !is_type(ct.as_deref(), "application/json")
        {
            return Err(StreamableHttpError::UnexpectedContentType(ct));
        }
        Ok(event_stream(response, None))
    }
}

impl StreamableHttpClient for RemoteClient {
    type Error = RequestFailed;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        _auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let (uri, message, headers) = (&uri, &message, &headers);
        let session = session_id.as_deref();
        self.with_auth(|token| async move {
            self.post_once(uri, message, session, token.as_deref(), headers)
                .await
        })
        .await
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        _auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        let token = self.token().await.ok().flatten();
        let response = self
            .request(
                self.http
                    .delete(uri.as_ref())
                    .header(SESSION_HEADER, session_id.as_ref()),
                token.as_deref(),
                &headers,
            )
            .send()
            .await
            .map_err(unsent)?;
        let status = response.status();
        let refused = status.is_client_error() || status.is_server_error();
        if refused && status != reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(server_error(format!("HTTP {}", status.as_u16())));
        }
        Ok(())
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        last_event_id: Option<String>,
        _auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<EventStream, HttpError> {
        let (uri, session, headers) = (&uri, &session_id, &headers);
        let last = last_event_id.as_deref();
        self.with_auth(|token| async move {
            self.get_once(uri, session, last, token.as_deref(), headers)
                .await
        })
        .await
    }
}

/// What the agent and API are told when only the user can unblock a server.
pub fn needs_authorization_message(name: &str) -> String {
    format!(
        "MCP server '{name}' needs the user to authorize Saturn. Ask them to click \
         Authorize on this integration in Saturn; its tools work once they finish."
    )
}

fn actor(row: &db::Integration) -> IntegrationActor {
    if row.created_by_kind == "user" {
        IntegrationActor::User(row.created_by_id.clone())
    } else {
        IntegrationActor::Agent(row.created_by_id.clone())
    }
}

impl McpSupervisor {
    fn remote_transition(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inner
            .remote_transitions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(id.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Connects a remote server, mirroring connecting → connected | error |
    /// needs_authorization into the row; returns its tool catalog. A failed
    /// connect keeps retrying in the background with backoff.
    pub async fn register_remote(&self, spec: RemoteSpec) -> Result<Vec<McpTool>, McpError> {
        self.register_remote_with_origin(spec, false).await
    }

    pub async fn register_remote_for_tool(
        &self,
        spec: RemoteSpec,
    ) -> Result<Vec<McpTool>, McpError> {
        self.register_remote_with_origin(spec, true).await
    }

    async fn register_remote_with_origin(
        &self,
        spec: RemoteSpec,
        inline: bool,
    ) -> Result<Vec<McpTool>, McpError> {
        let transition = self.remote_transition(&spec.integration_id);
        let _held = transition.lock().await;
        let result = self.connect_and_track(&spec, inline).await;
        if matches!(&result, Err(e) if !matches!(e, McpError::NeedsAuthorization(_) | McpError::NotRegistered(_)))
        {
            self.retry_remote(spec);
        }
        result
    }

    // The caller holds the transition lock through handshake and status changes.
    async fn connect_and_track(
        &self,
        spec: &RemoteSpec,
        inline: bool,
    ) -> Result<Vec<McpTool>, McpError> {
        let pool = &self.inner.pool;
        let int_id = spec.integration_id.clone();
        if !self.row_exists(&int_id).await {
            return Err(McpError::NotRegistered(int_id));
        }
        let _ = db::set_mcp_status(pool, &int_id, status::CONNECTING, None).await;
        let connect = self.connect_remote(spec);
        match self.with_stored_tools(&int_id, connect).await {
            Ok(handle) => {
                let tools = handle.tools.clone();
                self.inner
                    .handles
                    .write()
                    .await
                    .insert(int_id.clone(), handle);
                if !self.row_exists(&int_id).await {
                    self.inner.handles.write().await.remove(&int_id);
                    return Err(McpError::NotRegistered(int_id));
                }
                let _ = db::set_mcp_status(pool, &int_id, status::CONNECTED, Some(None)).await;
                self.drain_authorization_waiters(&int_id).await;
                Ok(tools)
            }
            Err(McpError::NeedsAuthorization(_)) => {
                let inline = inline
                    || waiters::has_reachable_waiter(pool, &int_id)
                        .await
                        .unwrap_or(false);
                Err(self.set_authorization_required(&int_id, inline).await)
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = db::set_mcp_status(pool, &int_id, status::ERROR, Some(Some(&msg))).await;
                warn!(integration_id = %int_id, error = %msg, "mcp remote: connect failed");
                Err(e)
            }
        }
    }

    async fn row_exists(&self, integration_id: &str) -> bool {
        matches!(
            db::get_integration(&self.inner.pool, integration_id).await,
            Ok(Some(_))
        )
    }

    /// Reconnects in the background while the row exists and stays in
    /// `error`; one loop per integration.
    fn retry_remote(&self, spec: RemoteSpec) {
        let id = spec.integration_id.clone();
        let stop = Arc::new(tokio::sync::Notify::new());
        {
            let mut retrying = self
                .inner
                .retrying
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if retrying.contains_key(&id) {
                return;
            }
            retrying.insert(id.clone(), stop.clone());
        }
        let supervisor = self.clone();
        tokio::spawn(async move {
            supervisor.retry_loop(spec, &stop).await;
            let mut retrying = supervisor
                .inner
                .retrying
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if retrying.get(&id).is_some_and(|s| Arc::ptr_eq(s, &stop)) {
                retrying.remove(&id);
            }
        });
    }

    async fn retry_loop(&self, spec: RemoteSpec, stop: &tokio::sync::Notify) {
        let pool = self.inner.pool.clone();
        let backoff = self.timing().retry_backoff.clone();
        let Some(last) = backoff.last().copied() else {
            return;
        };
        for attempt in 0usize.. {
            let wait = backoff.get(attempt).copied().unwrap_or(last);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = stop.notified() => return,
            }
            let transition = self.remote_transition(&spec.integration_id);
            let _held = transition.lock().await;
            let Ok(Some(row)) = db::get_integration(&pool, &spec.integration_id).await else {
                return;
            };
            let state = row.config.opt_str("status");
            let live = self
                .inner
                .handles
                .read()
                .await
                .contains_key(&spec.integration_id);
            if state != Some(status::ERROR) || live {
                return;
            }
            let Ok(current) = spec_from_row(&pool, &spec.credential_key, &row).await else {
                continue;
            };
            match self.connect_and_track(&current, false).await {
                Ok(_) => {
                    self.announce(&row, None).await;
                    info!(integration_id = %row.id, attempt, "mcp remote: reconnected");
                    return;
                }
                Err(McpError::NeedsAuthorization(_) | McpError::NotRegistered(_)) => return,
                Err(_) => {}
            }
        }
    }

    /// Connects with the URL's secrets substituted; any error text that
    /// carried one is redacted back to its placeholder.
    async fn connect_remote(&self, spec: &RemoteSpec) -> Result<McpHandle, McpError> {
        let endpoint =
            url_secret::substitute(&spec.url, &spec.url_secrets).map_err(McpError::Handshake)?;
        match self.connect_endpoint(spec, &endpoint).await {
            Err(McpError::NeedsAuthorization(msg)) => Err(McpError::NeedsAuthorization(msg)),
            Err(e) => Err(url_secret::redact_error(e, &spec.url_secrets)),
            connected => connected,
        }
    }

    async fn connect_endpoint(
        &self,
        spec: &RemoteSpec,
        endpoint: &str,
    ) -> Result<McpHandle, McpError> {
        let server = url::Url::parse(endpoint)
            .map_err(|e| McpError::Handshake(format!("invalid URL: {e}")))?;
        let reach = net::Reach::for_server(&server);
        net::check_url(endpoint, reach).map_err(McpError::Handshake)?;
        let http = net::client_with(reach, self.timing().call).map_err(McpError::Handshake)?;
        let stream_http =
            net::client_with(reach, net::IDLE_STREAM_TIMEOUT).map_err(McpError::Handshake)?;
        let auth = match &spec.auth {
            RemoteAuthMode::Bearer(token) => Auth::Bearer(token.clone()),
            RemoteAuthMode::OAuth | RemoteAuthMode::RequiredOAuth => match oauth::Grant::load(
                &self.inner.pool,
                &spec.credential_key,
                &spec.integration_id,
                &spec.url,
            )
            .await
            .map_err(McpError::Handshake)?
            {
                Some(grant) => Auth::Grant(grant),
                None if matches!(spec.auth, RemoteAuthMode::RequiredOAuth) => {
                    return Err(McpError::NeedsAuthorization(String::new()));
                }
                None => Auth::Anonymous,
            },
        };
        let needs_auth = Arc::new(AtomicBool::new(false));
        let client = RemoteClient {
            http,
            stream_http,
            auth: Arc::new(auth),
            needs_auth: needs_auth.clone(),
            url_secrets: Arc::new(spec.url_secrets.clone()),
            sent: Default::default(),
        };
        let mut config = StreamableHttpClientTransportConfig::with_uri(endpoint);
        config.reinit_on_expired_session = true;
        let transport = StreamableHttpClientTransport::with_client(client.clone(), config);
        let limit = self.timing().handshake;
        match McpHandle::start_within(&spec.integration_id, transport, limit).await {
            Ok(mut handle) => {
                handle.needs_auth = Some(needs_auth);
                handle.remote = Some(client);
                info!(integration_id = %spec.integration_id, "mcp remote: connected");
                Ok(handle)
            }
            Err(_) if needs_auth.load(Ordering::SeqCst) => {
                Err(McpError::NeedsAuthorization(String::new()))
            }
            Err(e) => Err(url_secret::redact_error(e, &client.secrets().await)),
        }
    }

    /// Emits `integration.updated`, plus `integration.authorization_required`
    /// when `parked` names the integration.
    async fn announce(&self, row: &db::Integration, parked: Option<(&str, bool)>) {
        let Some(events) = &self.inner.events else {
            return;
        };
        let agent_id = crate::tools::integration_auth::integration_target_for_event(
            &self.inner.pool,
            &row.created_by_id,
            row,
        )
        .await;
        let event =
            SystemEvent::integration_updated(&row.id, &agent_id, "mcp", ["status"], actor(row));
        crate::events::emit(events, event);
        if let Some((name, inline)) = parked {
            crate::events::emit(
                events,
                SystemEvent::IntegrationAuthorizationRequired {
                    id: row.id.clone(),
                    agent_id,
                    integration_name: name.to_string(),
                    inline,
                },
            );
        }
    }

    /// Only park the connection that raised this flag, not a newer handle.
    pub(super) async fn park_for_authorization(
        &self,
        integration_id: &str,
        origin: &Arc<AtomicBool>,
        inline: bool,
    ) -> Option<McpError> {
        let transition = self.remote_transition(integration_id);
        let _held = transition.lock().await;
        let same = self
            .inner
            .handles
            .read()
            .await
            .get(integration_id)
            .and_then(|h| h.needs_auth.as_ref())
            .is_some_and(|current| Arc::ptr_eq(current, origin));
        if !same {
            return self.authorization_error(integration_id).await;
        }
        Some(
            self.set_authorization_required(integration_id, inline)
                .await,
        )
    }

    async fn set_authorization_required(&self, integration_id: &str, inline: bool) -> McpError {
        let pool = &self.inner.pool;
        // Publish the state before competing callers can observe no handle.
        let _ = db::set_mcp_status(
            pool,
            integration_id,
            status::NEEDS_AUTHORIZATION,
            Some(None),
        )
        .await;
        self.inner.handles.write().await.remove(integration_id);
        let Ok(Some(row)) = db::get_integration(pool, integration_id).await else {
            return McpError::NotRegistered(integration_id.to_string());
        };
        self.announce(&row, Some((&row.title, inline))).await;
        McpError::NeedsAuthorization(needs_authorization_message(&row.title))
    }

    pub(super) async fn authorization_error(&self, integration_id: &str) -> Option<McpError> {
        let row = db::get_integration(&self.inner.pool, integration_id)
            .await
            .ok()
            .flatten()?;
        needs_authorization(&row)
            .then(|| McpError::NeedsAuthorization(needs_authorization_message(&row.title)))
    }

    /// Called after a connection succeeds and after a typed tool result commits.
    pub async fn notify_authorization_waiters(&self, integration_id: &str) {
        let transition = self.remote_transition(integration_id);
        let _held = transition.lock().await;
        self.drain_authorization_waiters(integration_id).await;
    }

    async fn drain_authorization_waiters(&self, integration_id: &str) {
        let live = self
            .inner
            .handles
            .read()
            .await
            .get(integration_id)
            .is_some_and(|h| {
                !h.running.is_closed()
                    && h.needs_auth
                        .as_ref()
                        .is_some_and(|flag| !flag.load(Ordering::SeqCst))
            });
        if !live {
            return;
        }
        match waiters::drain(&self.inner.pool, integration_id).await {
            Ok(messages) => {
                if let Some(events) = &self.inner.events {
                    for message in messages {
                        crate::events::emit_message_sent(events, &message);
                    }
                }
            }
            Err(e) => warn!(integration_id, error = %e, "mcp remote: could not notify waiters"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> RemoteClient {
        RemoteClient {
            http: reqwest::Client::new(),
            stream_http: reqwest::Client::new(),
            auth: Arc::new(Auth::Anonymous),
            needs_auth: Default::default(),
            url_secrets: Arc::new(HashMap::from([("KEY".into(), "12345678".into())])),
            sent: Default::default(),
        }
    }

    #[tokio::test]
    async fn a_token_stays_secret_after_newer_ones_were_sent() {
        let client = client();
        let send = |token: &str| {
            let request = client.http.get("http://localhost");
            let _ = client.request(request, Some(token), &HashMap::new());
        };
        for token in ["a-0", "b-0", "a-0"] {
            send(token);
        }
        let secrets = client.secrets().await;
        let shown = url_secret::redact("a-0 b-0 12345678", &secrets);
        let expected = "{credential:sent token} {credential:sent token -1} {credential:KEY}";
        assert_eq!(shown, expected);
        for n in 0..100 {
            send(&format!("c-{n}"));
        }
        assert_eq!(client.secrets().await.len(), 1 + MAX_SENT);
    }

    #[tokio::test]
    async fn a_refusal_shows_no_secret_that_is_a_number() {
        use wiremock::{matchers, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let body = serde_json::json!({"key": 12345678});
        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(403).set_body_json(body))
            .mount(&server)
            .await;
        let ping = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let ping = serde_json::from_value(ping).unwrap();
        let (uri, headers) = (server.uri(), HashMap::new());
        let client = client();
        let sent = client.post_once(&uri, &ping, None, None, &headers);
        let error = sent.await.unwrap_err().to_string();
        assert!(error.contains(r#"{"key":{credential:KEY}}"#), "{error}");
    }
}

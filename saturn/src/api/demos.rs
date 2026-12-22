//! Private human-authenticated app previews only; no public sharing route or toggle.
use super::{ApiError, AppState};
use crate::config::BashConfig;
use crate::events::SystemEvent;
use crate::tools::agent_ns::{require_from_bash_config, try_from_bash_config, AgentNs};
use crate::tools::child_process::OwnedProcess as AppProcess;
use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_extra::extract::cookie::Key;
use base64::Engine;
use futures::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::Path as FilePath;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{broadcast::error::RecvError, watch};

pub mod origin;

const MAX_APPS: usize = 64;
const MAX_BODY: usize = 512 * 1024;

#[derive(Clone, Default)]
pub struct DemoRegistry(Arc<Mutex<RegistryData>>);

#[derive(Default)]
struct RegistryData {
    targets: HashMap<String, Arc<Target>>,
    epochs: HashMap<String, u64>,
    global_epoch: u64,
    tickets: origin::Tickets,
    private_origins: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PublicationEpoch {
    agent: u64,
    global: u64,
}

impl RegistryData {
    fn epoch(&self, agent_id: &str) -> PublicationEpoch {
        PublicationEpoch {
            agent: self.epochs.get(agent_id).copied().unwrap_or(0),
            global: self.global_epoch,
        }
    }
}

struct Target {
    agent_id: String,
    port: u16,
    endpoint: Endpoint,
    stop: watch::Sender<bool>,
}

struct LifecycleGuard(DemoRegistry);
impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        self.0.stop_all();
    }
}

#[derive(Clone)]
enum Endpoint {
    Managed {
        config: Box<BashConfig>,
        namespace: AgentNs,
    },
    /// Host loopback listener of a same-UID child (native domain).
    Native,
}

impl Endpoint {
    async fn connect(&self, port: u16) -> Result<tokio::net::TcpStream, String> {
        match self {
            Endpoint::Managed { config, namespace } => {
                AgentNs::connect_tcp_bound(config, port, namespace).await
            }
            Endpoint::Native => tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|e| e.to_string()),
        }
    }
}

impl Target {
    async fn connect(&self) -> Result<tokio::net::TcpStream, String> {
        self.endpoint.connect(self.port).await
    }
}

impl DemoRegistry {
    fn data(&self) -> MutexGuard<'_, RegistryData> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub async fn publish(
        &self,
        agent_id: &str,
        config: &BashConfig,
        command: &str,
        working_dir: Option<&FilePath>,
        sandbox: &crate::tools::sandbox::SandboxPolicy,
    ) -> Result<String, String> {
        let epoch = self.publication_epoch(agent_id);
        if self.data().targets.len() >= MAX_APPS {
            return Err("Demo registry is full".into());
        }
        let namespace = try_from_bash_config(config)?;
        let mut selected = None;
        for _ in 0..8 {
            let port = match &namespace {
                Some(_) => AgentNs::unused_port(config).await?,
                None => crate::tools::native_exec::unused_port()?,
            };
            if !reserved_port(port) && !self.data().targets.values().any(|t| t.port == port) {
                selected = Some(port);
                break;
            }
        }
        let port = selected.ok_or("No unused demo port available")?;
        let child = match &namespace {
            Some(_) => AgentNs::spawn_app(config, command, working_dir, port)?,
            None => crate::tools::native_exec::spawn_app(command, working_dir, port, sandbox)?,
        };
        let mut process = AppProcess::new(child);
        let endpoint = match namespace {
            Some(namespace) => Endpoint::Managed {
                config: Box::new(config.clone()),
                namespace,
            },
            None => Endpoint::Native,
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if self.publication_epoch(agent_id) != epoch {
                return Err("Agent lifecycle changed while the app was starting".into());
            }
            if process.try_exited().map_err(|e| e.to_string())? {
                return Err("App exited before its PORT listener became ready".into());
            }
            if endpoint.connect(port).await.is_ok() {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("App did not listen on its assigned PORT within 15 seconds".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.register(agent_id, port, endpoint, process, epoch)
    }

    fn register(
        &self,
        agent_id: &str,
        port: u16,
        endpoint: Endpoint,
        mut process: AppProcess,
        epoch: PublicationEpoch,
    ) -> Result<String, String> {
        let (stop, mut stopped) = watch::channel(false);
        let id = uuid::Uuid::new_v4().to_string();
        let supervised_endpoint = endpoint.clone();
        let target = Arc::new(Target {
            agent_id: agent_id.into(),
            port,
            endpoint,
            stop,
        });
        {
            let mut entries = self.data();
            if entries.epoch(agent_id) != epoch {
                return Err("Agent lifecycle changed while the app was starting".into());
            }
            if entries.targets.len() >= MAX_APPS || entries.targets.values().any(|t| t.port == port)
            {
                return Err("Demo registry is full or assigned port is already registered".into());
            }
            entries.targets.insert(id.clone(), target);
        }
        let registry = Arc::downgrade(&self.0);
        let supervised_id = id.clone();
        tokio::spawn(async move {
            let generation_expired = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let current = match &supervised_endpoint {
                        Endpoint::Managed { config, namespace } => require_from_bash_config(config)
                            .is_ok_and(|current| &current == namespace),
                        Endpoint::Native => true,
                    };
                    if !current {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = process.wait_exited() => {},
                _ = stopped.changed() => {},
                _ = generation_expired => {},
            }
            if let Some(registry) = registry.upgrade() {
                registry
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .targets
                    .remove(&supervised_id);
            }
            process.terminate_and_reap().await;
        });
        Ok(id)
    }

    pub fn stop(&self, id: &str) -> bool {
        let target = self.data().targets.remove(id);
        if let Some(target) = &target {
            let _ = target.stop.send(true);
        }
        target.is_some()
    }

    pub fn stop_agent(&self, agent_id: &str) {
        let mut data = self.data();
        let epoch = data.epochs.entry(agent_id.into()).or_default();
        *epoch = epoch.wrapping_add(1);
        data.targets.retain(|_, target| {
            if target.agent_id == agent_id {
                let _ = target.stop.send(true);
                false
            } else {
                true
            }
        });
    }

    pub fn stop_all(&self) {
        let mut data = self.data();
        data.global_epoch = data.global_epoch.wrapping_add(1);
        for (_, target) in data.targets.drain() {
            let _ = target.stop.send(true);
        }
    }

    pub(crate) fn publication_epoch(&self, agent_id: &str) -> PublicationEpoch {
        self.data().epoch(agent_id)
    }

    pub(crate) fn registration_current(
        &self,
        agent_id: &str,
        id: &str,
        epoch: PublicationEpoch,
    ) -> bool {
        let data = self.data();
        data.epoch(agent_id) == epoch
            && data
                .targets
                .get(id)
                .is_some_and(|target| target.agent_id == agent_id)
    }

    /// Bind once to the canvas event stream in main. The returned task owns no
    /// event sender; stream closure stops every app before it exits. Lag and DB
    /// uncertainty fail closed, including publications still waiting for startup.
    pub fn bind_lifecycle(
        &self,
        pool: sqlx::SqlitePool,
        mut receiver: tokio::sync::broadcast::Receiver<SystemEvent>,
    ) -> tokio::task::JoinHandle<()> {
        let guard = LifecycleGuard(self.clone());
        tokio::spawn(async move {
            let registry = &guard.0;
            let mut check = tokio::time::interval(Duration::from_secs(1));
            check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    event = receiver.recv() => match event {
                        Ok(
                            SystemEvent::AgentStopped { id, .. }
                            | SystemEvent::AgentTerminated { id, .. },
                        ) => registry.stop_agent(&id),
                        Ok(SystemEvent::AgentsStoppedAll { .. }) | Err(RecvError::Lagged(_)) => {
                            registry.stop_all()
                        }
                        Ok(_) => {}
                        Err(RecvError::Closed) => {
                            registry.stop_all();
                            break;
                        }
                    },
                    _ = check.tick() => registry.stop_dead_agents(&pool).await,
                }
            }
        })
    }

    /// Stops apps whose agent is gone; any DB uncertainty stops them all.
    async fn stop_dead_agents(&self, pool: &sqlx::SqlitePool) {
        let agents: HashSet<_> = self
            .data()
            .targets
            .values()
            .map(|target| target.agent_id.clone())
            .collect();
        if agents.is_empty() {
            return;
        }
        let mut query =
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT id, status FROM agents WHERE id IN (");
        let mut ids = query.separated(", ");
        for id in &agents {
            ids.push_bind(id);
        }
        ids.push_unseparated(")");
        let rows = query.build_query_as::<(String, String)>().fetch_all(pool);
        // Bounded, so a busy or failed DB cannot block stop events indefinitely.
        let Ok(Ok(rows)) = tokio::time::timeout(Duration::from_secs(1), rows).await else {
            return self.stop_all();
        };
        let status: HashMap<_, _> = rows.into_iter().collect();
        for id in agents {
            if status.get(&id).is_none_or(|value| value == "terminated") {
                self.stop_agent(&id);
            }
        }
    }

    fn target(&self, id: &str) -> Option<Arc<Target>> {
        self.data().targets.get(id).cloned()
    }

    #[cfg(test)]
    fn insert_test_target(&self, agent_id: &str, port: u16) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        let target = Target {
            agent_id: agent_id.into(),
            port,
            endpoint: Endpoint::Native,
            stop: watch::channel(false).0,
        };
        self.data().targets.insert(id.clone(), Arc::new(target));
        id
    }
}

/// Ports Saturn and its proxy, visualizer and admin endpoints listen on.
pub(crate) const SATURN_PORTS: &[u16] = &[2019, 3000, 3100, 8080, 9000];

fn reserved_port(port: u16) -> bool {
    port < 1024 || SATURN_PORTS.contains(&port)
}

#[derive(Clone)]
pub struct DemoState {
    registry: DemoRegistry,
    /// `{path_prefix}/api/v1`; the viewer's broker URLs hang off it.
    api_base: String,
    /// Cookie key when previews use private `app-<id>.localhost` origins.
    app_origin: Option<Key>,
}

impl FromRef<AppState> for DemoState {
    fn from_ref(state: &AppState) -> Self {
        Self {
            registry: state.demos.clone(),
            api_base: state.config.api.api_base(),
            app_origin: origin::enabled(&state.config).then(|| state.session_key.clone()),
        }
    }
}

/// Outermost layer: every `*.localhost` Host is an app origin or refused, so
/// Saturn's own routes are never served to one.
pub async fn app_host_gate(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let demos = DemoState::from_ref(&state);
    origin::gate(&demos.registry, demos.app_origin.as_ref(), req, next).await
}

pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    DemoState: FromRef<S>,
{
    Router::new()
        .route("/demos/{id}/view", get(view))
        .route("/demos/{id}/http", post(http))
        .route("/demos/{id}/ws", get(websocket))
        .route("/demos/{id}", axum::routing::delete(stop))
}

fn unavailable() -> ApiError {
    ApiError::not_found("demo_unavailable", "App preview is no longer running")
}

fn invalid_request() -> ApiError {
    ApiError::bad_request(
        "invalid_demo_request",
        "Preview accepts only app-relative HTTP requests",
    )
}

async fn stop(
    State(state): State<DemoState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if !state.registry.stop(&id) {
        return Err(unavailable());
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn view(
    State(state): State<DemoState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    if state.registry.target(&id).is_none() {
        return Err(unavailable());
    }
    if let Some(app) = state
        .app_origin
        .as_ref()
        .and_then(|_| origin::app_origin_for(&headers, &id))
    {
        let ticket = state.registry.mint_ticket(&id).ok_or_else(unavailable)?;
        let location = format!("{app}{}?ticket={ticket}", origin::ENTER_PATH);
        let headers = [
            ("location", location.as_str()),
            ("referrer-policy", "no-referrer"),
            ("cache-control", "no-store"),
        ];
        return Ok((StatusCode::SEE_OTHER, headers).into_response());
    }
    let script_json = |source: &str| {
        serde_json::to_string(source)
            .unwrap()
            .replace('<', "\\u003c")
    };
    let source = include_str!("demos/viewer.js")
        .replace("__DEMO_ID_JSON__", &script_json(&id))
        .replace("__API_BASE_JSON__", &script_json(&state.api_base))
        .replace("__SHIM_JSON__", &script_json(include_str!("demos/shim.js")));
    let page = include_str!("demos/viewer.html").replace("__VIEWER_SOURCE__", &source);
    Ok((
        [
            ("content-security-policy", "default-src 'none'; script-src 'unsafe-inline' blob: data:; style-src 'unsafe-inline' blob: data:; img-src blob: data:; font-src blob: data:; connect-src 'self'; frame-src 'self' blob: about:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'self'"),
            ("referrer-policy", "no-referrer"),
            ("cache-control", "no-store"),
        ], Html(page),
    ).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpRequest {
    method: String,
    path: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    body_base64: String,
}

fn app_path(path: &str) -> Option<axum::http::uri::PathAndQuery> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains('#') || path.len() > 8192 {
        return None;
    }
    path.parse().ok()
}

fn app_header(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "content-type"
            | "range"
            | "if-none-match"
            | "if-modified-since"
            | "last-event-id"
    ) || (name.starts_with("x-")
        && !name.starts_with("x-saturn-")
        && !name.starts_with("x-forwarded-"))
}

async fn http(
    State(state): State<DemoState>,
    Path(id): Path<String>,
    Json(input): Json<HttpRequest>,
) -> Result<Response, ApiError> {
    let target = state.registry.target(&id).ok_or_else(unavailable)?;
    let path = app_path(&input.path).ok_or_else(invalid_request)?;
    let method = Method::from_bytes(input.method.as_bytes()).map_err(|_| invalid_request())?;
    if !matches!(
        method,
        Method::GET
            | Method::HEAD
            | Method::POST
            | Method::PUT
            | Method::PATCH
            | Method::DELETE
            | Method::OPTIONS
    ) || input.headers.len() > 32
    {
        return Err(invalid_request());
    }
    let body = base64::engine::general_purpose::STANDARD
        .decode(input.body_base64)
        .map_err(|_| invalid_request())?;
    if body.len() > MAX_BODY {
        return Err(invalid_request());
    }
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(path.as_str())
        .header("host", format!("127.0.0.1:{}", target.port))
        .header("connection", "close")
        .header("accept-encoding", "identity");
    for (name, value) in input.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid_request())?;
        if value.len() > 8192 {
            return Err(invalid_request());
        }
        if app_header(name.as_str()) {
            let value = HeaderValue::from_str(&value).map_err(|_| invalid_request())?;
            request = request.header(name, value);
        }
    }
    let request = request
        .body(Body::from(body))
        .map_err(|_| invalid_request())?;
    let stream = connect_or_stop(&state.registry, &id, &target).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| unavailable())?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response =
        match tokio::time::timeout(Duration::from_secs(15), sender.send_request(request)).await {
            Ok(Ok(response)) => response,
            _ => return Err(unavailable()),
        };
    let (parts, incoming) = response.into_parts();
    let mut response = Response::new(Body::new(incoming));
    *response.status_mut() = parts.status;
    for name in [
        "content-type",
        "content-encoding",
        "etag",
        "last-modified",
        "content-range",
        "accept-ranges",
    ] {
        if let Some(value) = parts.headers.get(name) {
            response.headers_mut().insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.clone(),
            );
        }
    }
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(response)
}

/// A dead upstream means the app is gone: stop it rather than retry.
async fn connect_or_stop(
    registry: &DemoRegistry,
    id: &str,
    target: &Target,
) -> Result<tokio::net::TcpStream, ApiError> {
    target.connect().await.map_err(|_| {
        registry.stop(id);
        unavailable()
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WsRequest {
    path: String,
}

async fn websocket(
    State(state): State<DemoState>,
    Path(id): Path<String>,
    Query(input): Query<WsRequest>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let target = state.registry.target(&id).ok_or_else(unavailable)?;
    let path = app_path(&input.path).ok_or_else(invalid_request)?;
    let stream = connect_or_stop(&state.registry, &id, &target).await?;
    let url = format!("ws://127.0.0.1:{}{}", target.port, path.as_str());
    let upstream = match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::client_async(url, stream),
    )
    .await
    {
        Ok(Ok((upstream, _))) => upstream,
        _ => return Err(unavailable()),
    };
    Ok(ws
        .max_message_size(MAX_BODY)
        .on_upgrade(move |browser| async move {
            let (mut browser_tx, mut browser_rx) = browser.split();
            let (mut app_tx, mut app_rx) = upstream.split();
            let to_app = async {
                while let Some(Ok(message)) = browser_rx.next().await {
                    let message = match message {
                        Message::Text(text) => {
                            tokio_tungstenite::tungstenite::Message::Text(text.to_string().into())
                        }
                        Message::Binary(bytes) => {
                            tokio_tungstenite::tungstenite::Message::Binary(bytes)
                        }
                        Message::Close(_) => break,
                        _ => continue,
                    };
                    if app_tx.send(message).await.is_err() {
                        break;
                    }
                }
            };
            let to_browser = async {
                while let Some(Ok(message)) = app_rx.next().await {
                    let message = match message {
                        tokio_tungstenite::tungstenite::Message::Text(text)
                            if text.len() <= MAX_BODY =>
                        {
                            Message::Text(text.to_string().into())
                        }
                        tokio_tungstenite::tungstenite::Message::Binary(bytes)
                            if bytes.len() <= MAX_BODY =>
                        {
                            Message::Binary(bytes)
                        }
                        tokio_tungstenite::tungstenite::Message::Close(_) => break,
                        _ => continue,
                    };
                    if browser_tx.send(message).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! { _ = to_app => {}, _ = to_browser => {} }
        })
        .into_response())
}

#[cfg(test)]
#[path = "demos/tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::app_state;

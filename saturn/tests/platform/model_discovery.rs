//! Provider model discovery (Anthropic, Gemini, OpenAI, DeepSeek): fetch and
//! pagination, settings-blob persistence, registry merge in `GET /models`,
//! context seeding, key-triggered refresh, the discover endpoint, catalog
//! hide/show and media reports — all against local mock APIs (no network).

use axum::http::StatusCode;
use saturn::api::AppState;
use saturn::config::Config;
use saturn::db;
use saturn::events::SystemEvent;
use saturn::model_discovery::{
    fetch_anthropic_models, fetch_deepseek_models, fetch_gemini_models, fetch_openai_models,
    find_discovered_for_model, id_matches_model, refresh_provider_models, DiscoveredModel,
};
use saturn::provider_keys::ProviderName;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use crate::common::{drain, exec, test_pool, wait_until, Api, WAIT_DEADLINE};
use crate::support::app_as;

const MODELS: &str = "/v1/models";
const GEMINI: &str = "/v1beta/models";

/// Serves `pages` in request order, repeating the last, with `status`.
struct Pages {
    status: u16,
    pages: Vec<String>,
    next: AtomicUsize,
}

impl Respond for Pages {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(self.status)
            .insert_header("content-type", "application/json")
            .set_body_string(self.pages[n.min(self.pages.len() - 1)].clone())
    }
}

/// Mock Models API at `route`; wiremock records every request it receives.
async fn mock_api(route: &str, status: u16, pages: Vec<String>) -> (String, MockServer) {
    let server = MockServer::start().await;
    let pages = Pages {
        status,
        pages,
        next: AtomicUsize::new(0),
    };
    Mock::given(method("GET"))
        .and(path(route))
        .respond_with(pages)
        .mount(&server)
        .await;
    (format!("{}{route}", server.uri()), server)
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.unwrap()
}

fn query(request: &Request) -> &str {
    request.url.query().unwrap_or_default()
}

fn page(models: &[(&str, &str, usize)], has_more: bool, last_id: &str) -> String {
    let data: Vec<Value> = models
        .iter()
        .map(|(id, name, max_input)| {
            json!({
                "id": id,
                "display_name": name,
                "created_at": "2026-01-01T00:00:00Z",
                "max_input_tokens": max_input,
                "max_tokens": 64_000,
            })
        })
        .collect();
    json!({ "data": data, "has_more": has_more, "last_id": last_id }).to_string()
}

fn nova_pages() -> Vec<String> {
    vec![
        page(
            &[("claude-nova-1", "Claude Nova 1", 500_000)],
            true,
            "claude-nova-1",
        ),
        page(
            &[("claude-nova-2", "Claude Nova 2", 200_000)],
            false,
            "claude-nova-2",
        ),
    ]
}

/// Gemini ListModels page; `methods` drives the agent-capability filter.
fn gemini_page(models: &[(&str, &str, usize, &[&str])], next_token: Option<&str>) -> String {
    let listed: Vec<Value> = models
        .iter()
        .map(|(name, display, input_limit, methods)| {
            json!({
                "name": format!("models/{name}"),
                "displayName": display,
                "inputTokenLimit": input_limit,
                "outputTokenLimit": 64_000,
                "supportedGenerationMethods": methods,
            })
        })
        .collect();
    let mut page = json!({ "models": listed });
    if let Some(token) = next_token {
        page["nextPageToken"] = json!(token);
    }
    page.to_string()
}

fn flash_page() -> String {
    gemini_page(
        &[("gemini-3.7-flash", "Flash", 1_000_000, &["generateContent"])],
        None,
    )
}

fn openai_page(ids: &[&str]) -> String {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "object": "model", "owned_by": "openai"}))
        .collect();
    json!({"object": "list", "data": data}).to_string()
}

/// DeepSeek Models API page: OpenAI-shaped (`object: "list"`), unpaginated.
fn deepseek_page(ids: &[&str]) -> String {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "object": "model", "created": 1_700_000_000, "owned_by": "deepseek"}))
        .collect();
    json!({ "object": "list", "data": data }).to_string()
}

async fn fetch(
    provider: ProviderName,
    url: &str,
    key: &str,
) -> Result<Vec<DiscoveredModel>, String> {
    match provider {
        ProviderName::Anthropic => fetch_anthropic_models(url, key).await,
        ProviderName::Gemini => fetch_gemini_models(url, key).await,
        ProviderName::OpenAI => fetch_openai_models(url, key).await,
        ProviderName::DeepSeek => fetch_deepseek_models(url, key).await,
        other => panic!("{} has no fetcher", other.as_str()),
    }
}

async fn fetched_ids(provider: ProviderName, url: &str) -> Vec<String> {
    let models = fetch(provider, url, "test-key").await.unwrap();
    models.into_iter().map(|m| m.id).collect()
}

/// Anthropic row with a recognisable label and a reported 64K output limit.
fn discovered(id: &str, max_input: Option<usize>) -> DiscoveredModel {
    DiscoveredModel {
        display_name: format!("{id} (display)"),
        max_output_tokens: Some(64_000),
        ..listed(ProviderName::Anthropic, id, "", max_input)
    }
}

/// A row as `provider`'s fetcher builds it; a known window implies 64K out.
fn listed(
    provider: ProviderName,
    id: &str,
    display: &str,
    window: Option<usize>,
) -> DiscoveredModel {
    DiscoveredModel {
        id: id.to_string(),
        display_name: display.to_string(),
        provider,
        max_input_tokens: window,
        max_output_tokens: window.map(|_| 64_000),
        supports_thinking: None,
    }
}

fn config_for(provider: ProviderName, url: &str) -> Config {
    let mut cfg = Config::default();
    let slot = match provider {
        ProviderName::Anthropic => &mut cfg.discovery.anthropic_models_url,
        ProviderName::Gemini => &mut cfg.discovery.gemini_models_url,
        ProviderName::OpenAI => &mut cfg.discovery.openai_models_url,
        ProviderName::DeepSeek => &mut cfg.discovery.deepseek_models_url,
        other => panic!("{} has no discovery URL", other.as_str()),
    };
    *slot = url.to_string();
    cfg
}

/// The pool, store and event channel a refresh commits through.
struct Rig {
    pool: SqlitePool,
    store: Arc<RwLock<Vec<DiscoveredModel>>>,
    events: broadcast::Sender<SystemEvent>,
    rx: broadcast::Receiver<SystemEvent>,
}

impl Rig {
    /// `previous` in the store only.
    async fn new(previous: Vec<DiscoveredModel>) -> Self {
        let (events, rx) = broadcast::channel(64);
        Self {
            pool: test_pool().await,
            store: Arc::new(RwLock::new(previous)),
            events,
            rx,
        }
    }

    /// `previous` in the store and the persisted blob.
    async fn seeded(previous: Vec<DiscoveredModel>) -> Self {
        let rig = Self::new(previous.clone()).await;
        db::set_discovered_models(&rig.pool, &previous)
            .await
            .unwrap();
        rig
    }

    async fn refresh(&self, provider: ProviderName, url: &str, key: &str) -> Result<bool, String> {
        refresh_provider_models(&self.pool, provider, url, key, &self.store, &self.events).await
    }

    fn stored(&self) -> Vec<DiscoveredModel> {
        self.store.read().unwrap().clone()
    }

    async fn persisted(&self) -> Vec<DiscoveredModel> {
        db::get_discovered_models(&self.pool).await.unwrap()
    }

    /// Store and persisted blob agree (a restart must not resurrect a set).
    async fn assert_consistent(&self, why: &str) -> Vec<DiscoveredModel> {
        let stored = self.stored();
        assert_eq!(
            self.persisted().await,
            stored,
            "{why}: blob and store diverged"
        );
        stored
    }

    /// Every queued event: a `models.updated` provider, else its debug form.
    fn updates(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        for event in drain(&mut self.rx) {
            events.push(match event {
                SystemEvent::ModelsUpdated { provider } => provider,
                other => format!("{other:?}"),
            });
        }
        events
    }
}

fn set_key(state: &AppState, provider: ProviderName, key: &str) {
    state
        .provider_keys
        .write()
        .unwrap()
        .set(provider, key.into());
}

fn seed(state: &AppState, models: Vec<DiscoveredModel>) {
    *state.discovered_models.write().unwrap() = models;
}

async fn models(api: &Api) -> Vec<Value> {
    let body = api.get("/api/v1/models").await.ok();
    body["models"].as_array().unwrap().clone()
}

fn with_id<'a>(rows: &'a [Value], id: &str) -> Vec<&'a Value> {
    rows.iter().filter(|m| m["id"] == id).collect()
}

#[tokio::test]
async fn fetch_follows_pagination_to_exhaustion() {
    let (url, server) = mock_api(MODELS, 200, nova_pages()).await;
    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "claude-nova-1");
    assert_eq!(models[0].display_name, "Claude Nova 1");
    assert_eq!(models[0].max_input_tokens, Some(500_000));
    assert_eq!(models[0].max_output_tokens, Some(64_000));
    assert_eq!(models[1].id, "claude-nova-2");

    let requests = requests(&server).await;
    assert_eq!(requests.len(), 2, "must fetch every page");
    let (first, second) = (query(&requests[0]), query(&requests[1]));
    assert!(first.contains("limit=100"), "page 1: {first}");
    assert!(
        !first.contains("after_id"),
        "page 1 must not send a cursor: {first}"
    );
    assert!(
        second.contains("after_id=claude-nova-1"),
        "page 2 must send the cursor: {second}"
    );
    assert!(second.contains("limit=100"), "page 2: {second}");
    for request in &requests {
        let header = |name: &str| request.headers.get(name).unwrap().to_str().unwrap();
        assert_eq!(
            header("x-api-key"),
            "sk-ant-test",
            "every page must carry x-api-key"
        );
        assert_eq!(
            header("anthropic-version"),
            "2023-06-01",
            "every page must carry anthropic-version"
        );
    }
}

/// Keys ride a header and never the query string (URLs leak into logs).
#[tokio::test]
async fn fetch_sends_the_key_by_header_never_in_the_query() {
    for (provider, route, body, header, expected) in [
        (
            ProviderName::Gemini,
            GEMINI,
            flash_page(),
            "x-goog-api-key",
            "gk-secret",
        ),
        (
            ProviderName::OpenAI,
            MODELS,
            openai_page(&["gpt-5.2"]),
            "authorization",
            "Bearer gk-secret",
        ),
        (
            ProviderName::DeepSeek,
            MODELS,
            deepseek_page(&["deepseek-chat"]),
            "authorization",
            "Bearer gk-secret",
        ),
    ] {
        let (url, server) = mock_api(route, 200, vec![body]).await;
        fetch(provider, &url, "gk-secret").await.unwrap();
        let requests = requests(&server).await;
        let sent = requests[0].headers.get(header).map(|v| v.to_str().unwrap());
        assert_eq!(
            sent,
            Some(expected),
            "{}: key must ride the header",
            provider.as_str()
        );
        assert!(
            !query(&requests[0]).contains("gk-secret"),
            "{}: key reached the query string",
            provider.as_str()
        );
    }
}

#[tokio::test]
async fn has_more_without_last_id_falls_back_to_last_data_id() {
    let page1 = json!({
        "data": [
            { "id": "claude-nova-1", "display_name": "Claude Nova 1", "max_input_tokens": 500_000 },
        ],
        "has_more": true,
    })
    .to_string();
    let page2 = nova_pages().pop().unwrap();
    let (url, server) = mock_api(MODELS, 200, vec![page1, page2]).await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    assert_eq!(models.len(), 2);
    let second = query(&requests(&server).await[1]).to_string();
    assert!(
        second.contains("after_id=claude-nova-1"),
        "cursor must fall back to the last data id: {second}"
    );
}

#[tokio::test]
async fn anthropic_fetch_fails_on_bad_status_cursor_or_body() {
    let looping = page(&[("claude-loop", "Loop", 200_000)], true, "claude-loop");
    let cursorless = json!({ "data": [], "has_more": true }).to_string();
    let truncated = vec![nova_pages().remove(0), "{ not json".to_string()];
    for (status, pages, error, min_hits, why) in [
        (500, vec!["boom".to_string()], "500", 1, "non-2xx status"),
        (
            200,
            vec![cursorless],
            "without a cursor",
            1,
            "has_more without a cursor",
        ),
        (
            200,
            vec![looping],
            "exceeded",
            2,
            "runaway pagination stops at the page cap",
        ),
        (200, truncated, "malformed", 2, "malformed page"),
    ] {
        let (url, server) = mock_api(MODELS, status, pages).await;
        let err = fetch_anthropic_models(&url, "sk-ant-test")
            .await
            .expect_err(why);
        assert!(err.contains(error), "{why}: {err}");
        assert!(requests(&server).await.len() >= min_hits, "{why}");
    }
}

#[tokio::test]
async fn cross_page_duplicate_ids_collapse_to_one_entry() {
    let mut pages = nova_pages();
    pages[1] = page(
        &[
            ("claude-nova-1", "Claude Nova 1", 500_000),
            ("claude-nova-2", "Claude Nova 2", 200_000),
        ],
        false,
        "claude-nova-2",
    );
    let (url, _server) = mock_api(MODELS, 200, pages).await;
    let ids = fetched_ids(ProviderName::Anthropic, &url).await;
    assert_eq!(ids, ["claude-nova-1", "claude-nova-2"]);
}

#[tokio::test]
async fn fetch_tolerates_missing_metadata_and_floors_tiny_windows() {
    let body = json!({
        "data": [
            { "id": "claude-min", "type": "model" },
            { "id": "claude-tiny", "display_name": "Tiny", "max_input_tokens": 999 },
        ],
        "has_more": false,
    })
    .to_string();
    let (url, _server) = mock_api(MODELS, 200, vec![body]).await;

    let models = fetch_anthropic_models(&url, "sk-ant-test").await.unwrap();
    // Absent display_name falls back to the id; absent metadata stays unset.
    assert_eq!(models[0].display_name, "claude-min");
    assert_eq!(models[0].max_input_tokens, None);
    // A window below the compaction floor is treated as unknown, not seeded.
    assert_eq!(models[1].max_input_tokens, None);
}

/// A failed, malformed or empty refresh keeps the previous set in the store
/// and the blob, and emits nothing.
#[tokio::test]
async fn failed_refresh_keeps_the_previous_set_and_emits_nothing() {
    let deepseek_key = "sk-ds-must-not-leak";
    let leaky = json!({"error": deepseek_key}).to_string();
    let cases = [
        (
            ProviderName::Anthropic,
            mock_api(
                MODELS,
                200,
                vec![nova_pages().remove(0), "{ not json".into()],
            )
            .await,
            "sk-ant-test",
            discovered("claude-old", Some(200_000)),
            "malformed page",
        ),
        (
            ProviderName::Gemini,
            mock_api(GEMINI, 200, vec!["{}".into()]).await,
            "gk-test",
            listed(
                ProviderName::Gemini,
                "gemini::gemini-3.7-flash",
                "Flash",
                Some(1_000_000),
            ),
            "a 200 without `models` over a non-empty slice",
        ),
        (
            ProviderName::DeepSeek,
            mock_api(MODELS, 502, vec![leaky]).await,
            deepseek_key,
            listed(
                ProviderName::DeepSeek,
                "deepseek::deepseek-old",
                "deepseek-old",
                None,
            ),
            "upstream 502 echoing the key",
        ),
    ];
    for (provider, (url, server), key, previous, why) in cases {
        let mut rig = Rig::seeded(vec![previous.clone()]).await;
        let error = rig.refresh(provider, &url, key).await.expect_err(why);
        let stored = rig.stored();
        assert_eq!(stored, std::slice::from_ref(&previous), "{why}: store kept");
        assert_eq!(
            rig.persisted().await,
            [previous],
            "{why}: blob keeps the old set"
        );
        assert!(
            rig.updates().is_empty(),
            "{why}: no models.updated on failure"
        );

        if provider == ProviderName::DeepSeek {
            let requests = requests(&server).await;
            assert_eq!(requests.len(), 1, "failure is not retried");
            assert_eq!(error, "models API returned 502 Bad Gateway");
            assert!(!error.contains(key), "API key leaked in error: {error}");
            let auth = requests[0].headers.get("authorization").unwrap();
            assert_eq!(auth.to_str().unwrap(), format!("Bearer {key}"));
            assert!(
                !query(&requests[0]).contains(key),
                "API key leaked in URL query"
            );
        }
    }
}

#[tokio::test]
async fn refresh_replaces_set_persists_blob_and_emits_models_updated() {
    let nova = page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    );
    let (url, _server) = mock_api(MODELS, 200, vec![nova]).await;
    let mut rig = Rig::seeded(vec![discovered("claude-retired", Some(100_000))]).await;

    assert!(rig
        .refresh(ProviderName::Anthropic, &url, "sk-ant-test")
        .await
        .unwrap());
    let now = rig
        .assert_consistent("fresh-start path reads the blob")
        .await;
    assert_eq!(now.len(), 1, "refresh replaces the whole set");
    assert_eq!(now[0].id, "claude-nova-1");
    assert_eq!(rig.updates(), ["anthropic"]);

    let changed = rig
        .refresh(ProviderName::Anthropic, &url, "sk-ant-test")
        .await;
    assert!(
        !changed.unwrap(),
        "identical second refresh is not a change"
    );
    assert!(rig.updates().is_empty(), "unchanged refresh must not emit");
}

#[tokio::test]
async fn reordered_identical_set_is_not_a_change() {
    let both = page(
        &[
            ("claude-nova-1", "Claude Nova 1", 500_000),
            ("claude-nova-2", "Claude Nova 2", 200_000),
        ],
        false,
        "claude-nova-2",
    );
    let (url, _server) = mock_api(MODELS, 200, vec![both]).await;
    // Same set as the mock serves, opposite order (fields must match).
    let previous = vec![
        listed(
            ProviderName::Anthropic,
            "claude-nova-2",
            "Claude Nova 2",
            Some(200_000),
        ),
        listed(
            ProviderName::Anthropic,
            "claude-nova-1",
            "Claude Nova 1",
            Some(500_000),
        ),
    ];
    let mut rig = Rig::seeded(previous.clone()).await;

    let changed = rig
        .refresh(ProviderName::Anthropic, &url, "sk-ant-test")
        .await;
    assert!(!changed.unwrap(), "an API-side reorder is not a change");
    assert_eq!(rig.stored(), previous);
    assert!(rig.updates().is_empty(), "no models.updated on a reorder");
}

#[tokio::test]
async fn corrupt_discovered_blob_degrades_to_empty() {
    let pool = test_pool().await;
    db::set_setting(&pool, db::DISCOVERED_MODELS_KEY, "{ not json")
        .await
        .unwrap();
    assert!(db::get_discovered_models(&pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn legacy_blob_without_provider_reads_back_as_anthropic() {
    let pool = test_pool().await;
    // Exactly what pre-multi-provider Saturn persisted: no `provider` field.
    let legacy = json!([{
        "id": "claude-nova-1",
        "display_name": "Claude Nova 1",
        "max_input_tokens": 500_000,
    }])
    .to_string();
    db::set_setting(&pool, db::DISCOVERED_MODELS_KEY, &legacy)
        .await
        .unwrap();

    let models = db::get_discovered_models(&pool).await.unwrap();
    assert_eq!(models.len(), 1, "legacy blob must still deserialize");
    assert_eq!(models[0].provider, ProviderName::Anthropic);
}

/// Two refreshes with different sets racing on one store/pool: whatever
/// order they land in, the persisted blob and the in-memory store agree.
#[tokio::test]
async fn concurrent_refreshes_keep_store_and_blob_consistent() {
    let set_a = page(&[("claude-set-a", "Set A", 300_000)], false, "claude-set-a");
    let set_b = page(&[("claude-set-b", "Set B", 400_000)], false, "claude-set-b");
    let (url_a, _a) = mock_api(MODELS, 200, vec![set_a]).await;
    let (url_b, _b) = mock_api(MODELS, 200, vec![set_b]).await;
    let rig = Rig::new(Vec::new()).await;

    for _ in 0..8 {
        let _ = tokio::join!(
            rig.refresh(ProviderName::Anthropic, &url_a, "sk-ant-test"),
            rig.refresh(ProviderName::Anthropic, &url_b, "sk-ant-test"),
        );
        rig.assert_consistent("racing refreshes").await;
    }
}

/// A slow refresh that starts first serializes the whole fetch→swap section:
/// one started while it is in flight fetches after it and lands last, so the
/// stale set never overwrites the fresher one.
#[tokio::test]
async fn stale_in_flight_fetch_cannot_clobber_fresher_refresh() {
    let slow = MockServer::start().await;
    let stale = page(&[("claude-stale", "Stale", 300_000)], false, "claude-stale");
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(stale)
                .set_delay(Duration::from_millis(600)),
        )
        .mount(&slow)
        .await;
    let stale_url = format!("{}{MODELS}", slow.uri());
    let fresh = page(&[("claude-fresh", "Fresh", 400_000)], false, "claude-fresh");
    let (fresh_url, _fresh) = mock_api(MODELS, 200, vec![fresh]).await;
    let rig = Rig::new(Vec::new()).await;

    let fresh_after_stale_started = async {
        wait_until("stale fetch started", WAIT_DEADLINE, || async {
            !requests(&slow).await.is_empty()
        })
        .await;
        rig.refresh(ProviderName::Anthropic, &fresh_url, "sk-ant-test")
            .await
    };
    let _ = tokio::join!(
        rig.refresh(ProviderName::Anthropic, &stale_url, "sk-ant-test"),
        fresh_after_stale_started,
    );

    let final_set = rig.assert_consistent("after both refreshes").await;
    assert_eq!(final_set.len(), 1);
    assert_eq!(
        final_set[0].id, "claude-fresh",
        "the later-started refresh must win"
    );
}

/// Exact or dated-snapshot ids match a builtin; variant suffixes never do.
#[test]
fn id_matches_model_rejects_non_dated_suffixes() {
    for (id, matches) in [
        ("claude-opus-4-8", true),
        ("claude-opus-4-8-20260115", true),
        ("claude-opus-4-8-1m-20260115", false),
        ("claude-opus-4-8-fast", false),
        ("claude-opus-4-8-2026011", false),
        ("claude-opus-4-8-202601150", false),
        ("claude-opus-4-8-2026a115", false),
        ("claude-opus-4-80-20260115", false),
        ("claude-opus-4-820260115", false),
    ] {
        assert_eq!(id_matches_model(id, "claude-opus-4-8"), matches, "{id}");
    }
}

#[test]
fn newest_dated_snapshot_wins_regardless_of_api_order() {
    let models = vec![
        discovered("claude-opus-4-8-20250101", Some(500_000)),
        discovered("claude-opus-4-8-20260115", Some(900_000)),
    ];
    let reversed: Vec<_> = models.iter().rev().cloned().collect();
    for listing in [models, reversed] {
        let found = find_discovered_for_model(&listing, "claude-opus-4-8").unwrap();
        assert_eq!(found.id, "claude-opus-4-8-20260115");
    }
}

#[tokio::test]
async fn startup_init_seeds_from_blob_and_skips_refresh_without_key() {
    let claude_new = page(
        &[("claude-new", "Claude New", 300_000)],
        false,
        "claude-new",
    );
    let (url, server) = mock_api(MODELS, 200, vec![claude_new]).await;
    let rig = Rig::seeded(vec![discovered("claude-old", Some(200_000))]).await;
    let keys = Arc::new(RwLock::new(saturn::provider_keys::ProviderKeys::empty()));

    let store = saturn::model_discovery::init_discovered_models(
        &rig.pool,
        &config_for(ProviderName::Anthropic, &url),
        &keys,
        &rig.events,
    )
    .await
    .unwrap();
    assert_eq!(
        *store.read().unwrap(),
        rig.stored(),
        "store must seed from the persisted blob"
    );
    // Negative wait: a background refresh would have fetched by now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        requests(&server).await.is_empty(),
        "no refresh without a key"
    );
}

#[tokio::test]
async fn startup_init_with_key_spawns_refresh_that_lands() {
    let claude_new = page(
        &[("claude-new", "Claude New", 300_000)],
        false,
        "claude-new",
    );
    let (url, _server) = mock_api(MODELS, 200, vec![claude_new]).await;
    let mut rig = Rig::seeded(vec![discovered("claude-old", Some(200_000))]).await;
    let mut keys = saturn::provider_keys::ProviderKeys::empty();
    keys.set(ProviderName::Anthropic, "sk-ant-test".to_string());
    let keys = Arc::new(RwLock::new(keys));

    let store = saturn::model_discovery::init_discovered_models(
        &rig.pool,
        &config_for(ProviderName::Anthropic, &url),
        &keys,
        &rig.events,
    )
    .await
    .unwrap();
    wait_until(
        "startup init must spawn a refresh when a key exists",
        WAIT_DEADLINE,
        || async { store.read().unwrap().first().map(|m| m.id.as_str()) == Some("claude-new") },
    )
    .await;
    assert_eq!(
        rig.persisted().await[0].id,
        "claude-new",
        "refresh must persist the new blob"
    );
    match rig.rx.recv().await {
        Ok(SystemEvent::ModelsUpdated { provider }) => assert_eq!(provider, "anthropic"),
        other => panic!("expected ModelsUpdated, got {other:?}"),
    }
}

#[tokio::test]
async fn get_models_merges_discovered_entries_with_builtins() {
    let (api, state) = app_as(Config::default(), "discovery-merge").await;
    set_key(&state, ProviderName::Anthropic, "sk-ant-test");
    seed(
        &state,
        vec![
            discovered("claude-nova-1", Some(500_000)),
            discovered("claude-opus-4-8", Some(300_000)),
        ],
    );
    let models = models(&api).await;

    // Unknown id → new dispatchable Anthropic entry grouped with the family.
    let nova = with_id(&models, "claude-nova-1")[0];
    assert_eq!(nova["source"], "discovered");
    assert_eq!(nova["provider"], "anthropic");
    assert_eq!(nova["group"], "Anthropic");
    assert_eq!(nova["label"], "claude-nova-1 (display)");
    assert_eq!(nova["recommended"], false);
    assert_eq!(nova["tier_hint"], Value::Null);
    assert_eq!(nova["dispatchable"], true);
    assert_eq!(nova["max_input_tokens"], 500_000);
    assert_eq!(nova["max_output_tokens"], 64_000);

    // Already-builtin id: the builtin row wins but gains the metadata; no
    // duplicate discovered row appears.
    let opus_rows = with_id(&models, "claude-opus-4-8");
    assert_eq!(opus_rows.len(), 1);
    assert_eq!(opus_rows[0]["source"], "builtin");
    assert_eq!(opus_rows[0]["label"], "Claude Opus 4.8");
    assert_eq!(opus_rows[0]["max_input_tokens"], 300_000);
    // Non-discovered builtins expose no metadata fields.
    let kimi = with_id(&models, "kimi-k2.6")[0];
    assert!(kimi.get("max_input_tokens").is_none());
}

#[tokio::test]
async fn get_models_discovered_entries_not_dispatchable_without_key() {
    let (api, state) = app_as(Config::default(), "discovery-nokey").await;
    seed(&state, vec![discovered("claude-nova-1", Some(500_000))]);
    let models = models(&api).await;
    assert_eq!(with_id(&models, "claude-nova-1")[0]["dispatchable"], false);
}

#[tokio::test]
async fn discovered_model_is_valid_for_agents_settings_and_tiers() {
    let (api, state) = app_as(Config::default(), "discovery-validity").await;
    seed(&state, vec![discovered("claude-nova-1", Some(500_000))]);

    let body = json!({"title": "Nova agent", "model": "claude-nova-1"});
    let created = api
        .post("/api/v1/agents", body)
        .await
        .is(StatusCode::CREATED);
    let agent_uri = format!("/api/v1/agents/{}", created["id"].as_str().unwrap());
    for (model, status) in [
        ("claude-nova-1", StatusCode::OK),
        ("claude-nova-9", StatusCode::BAD_REQUEST),
    ] {
        let reply = api.put(&agent_uri, json!({ "model": model })).await;
        assert_eq!(reply.status, status, "agent update to {model}");
    }
    let body = json!({"model": "claude-nova-1", "max_tokens": 400_000});
    api.post("/api/v1/settings/model-context", body)
        .await
        .is(StatusCode::NO_CONTENT);
    let body = json!({"powerful": "claude-nova-1"});
    api.post("/api/v1/settings/tier-models", body)
        .await
        .is(StatusCode::NO_CONTENT);
    let tiers = api.get("/api/v1/settings/tier-models").await.ok();
    assert_eq!(
        tiers["powerful"], "claude-nova-1",
        "tier reload keeps the id"
    );

    // Discovery must not disable typo-catching.
    let body = json!({"title": "Typo agent", "model": "claude-nova-9"});
    api.post("/api/v1/agents", body)
        .await
        .is(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_model_context_exposes_discovered_defaults() {
    let (api, state) = app_as(Config::default(), "discovery-context").await;
    seed(
        &state,
        vec![
            discovered("claude-nova-1", Some(500_000)),
            discovered("claude-mystery", None),
        ],
    );
    let body = api.get("/api/v1/settings/model-context").await.ok();
    let seeded = &body["discovered"]["claude-nova-1"];
    assert_eq!(seeded["max_tokens"], 500_000);
    assert_eq!(seeded["compact_threshold"], 400_000);
    // No window: global window defaults, but the reported output limit shows.
    let mystery = &body["discovered"]["claude-mystery"];
    assert_eq!(mystery["max_tokens"], body["global"]["max_tokens"]);
    assert!(mystery["max_output_tokens"].is_u64(), "{mystery}");
}

/// A key POST for a discovery provider schedules a fire-and-forget refresh
/// whose rows reach `GET /models` and the persisted blob.
#[tokio::test]
async fn provider_key_post_triggers_background_discovery() {
    let nova = page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    );
    let gemini = gemini_page(
        &[(
            "gemini-9-flash",
            "Gemini 9 Flash",
            1_000_000,
            &["generateContent"],
        )],
        None,
    );
    for (provider, route, body, listed_id) in [
        (ProviderName::Anthropic, MODELS, nova, "claude-nova-1"),
        (
            ProviderName::Gemini,
            GEMINI,
            gemini,
            "gemini::gemini-9-flash",
        ),
        (
            ProviderName::OpenAI,
            MODELS,
            openai_page(&["gpt-5.2"]),
            "openai::gpt-5.2",
        ),
        (
            ProviderName::DeepSeek,
            MODELS,
            deepseek_page(&["deepseek-nova", "deepseek-flash"]),
            "deepseek::deepseek-nova",
        ),
    ] {
        let name = provider.as_str();
        let (url, server) = mock_api(route, 200, vec![body]).await;
        let (api, state) = app_as(config_for(provider, &url), &format!("{name}-key-trigger")).await;
        let key = json!({"provider": name, "value": "live-key"});
        api.post("/api/v1/provider-keys", key)
            .await
            .is(StatusCode::NO_CONTENT);

        let what = format!("discovered {name} model must reach GET /models");
        wait_until(&what, WAIT_DEADLINE, || async {
            models(&api).await.iter().any(|m| {
                m["id"] == listed_id && m["source"] == "discovered" && m["dispatchable"] == true
            })
        })
        .await;
        assert!(
            !requests(&server).await.is_empty(),
            "{name}: key POST must fetch"
        );
        let persisted = db::get_discovered_models(&state.pool).await.unwrap();
        assert_eq!(
            persisted[0].id, listed_id,
            "{name}: refresh persisted the blob"
        );

        if provider == ProviderName::DeepSeek {
            // An id a builtin genai name already represents enriches that
            // row rather than adding a second picker entry.
            let models = models(&api).await;
            let builtin_rows = with_id(&models, "deepseek-flash");
            assert_eq!(builtin_rows.len(), 1);
            assert_eq!(builtin_rows[0]["source"], "builtin");
            assert!(with_id(&models, "deepseek::deepseek-flash").is_empty());
            assert!(persisted.iter().any(|m| m.id == "deepseek::deepseek-flash"));
        }
    }
}

#[tokio::test]
async fn post_non_discovery_key_does_not_trigger_refresh() {
    let (url, server) = mock_api(MODELS, 200, vec![page(&[], false, "")]).await;
    let (api, _state) = app_as(
        config_for(ProviderName::Anthropic, &url),
        "discovery-no-trigger",
    )
    .await;
    let key = json!({"provider": "groq", "value": "gq-test"});
    api.post("/api/v1/provider-keys", key)
        .await
        .is(StatusCode::NO_CONTENT);
    // Negative wait: a background refresh would have fetched by now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn dated_snapshot_ids_attach_to_builtins_without_duplicate_rows() {
    let (api, state) = app_as(Config::default(), "discovery-dated").await;
    set_key(&state, ProviderName::Anthropic, "sk-ant-test");
    // The live API lists a dated snapshot, not the undated builtin name.
    seed(
        &state,
        vec![discovered("claude-opus-4-8-20260115", Some(900_000))],
    );
    let models = models(&api).await;
    let opus_rows = with_id(&models, "claude-opus-4-8");
    assert_eq!(opus_rows.len(), 1);
    assert_eq!(opus_rows[0]["source"], "builtin");
    assert_eq!(
        opus_rows[0]["max_input_tokens"], 900_000,
        "builtin must gain the dated snapshot's metadata"
    );
    assert!(
        with_id(&models, "claude-opus-4-8-20260115").is_empty(),
        "dated snapshot of a builtin must not render as a duplicate row"
    );

    // A dated id with no builtin family still appears as discovered.
    seed(
        &state,
        vec![discovered("claude-nova-1-20260115", Some(500_000))],
    );
    let models = self::models(&api).await;
    assert_eq!(
        with_id(&models, "claude-nova-1-20260115")[0]["source"],
        "discovered"
    );

    // Exact id wins over a dated snapshot when both are listed.
    seed(
        &state,
        vec![
            discovered("claude-opus-4-8-20260115", Some(900_000)),
            discovered("claude-opus-4-8", Some(800_000)),
        ],
    );
    let models = self::models(&api).await;
    assert_eq!(
        with_id(&models, "claude-opus-4-8")[0]["max_input_tokens"],
        800_000
    );
}

#[tokio::test]
async fn dated_snapshot_seeds_context_for_builtin_genai_name() {
    let (api, state) = app_as(Config::default(), "discovery-dated-ctx").await;
    seed(
        &state,
        vec![discovered("claude-opus-4-8-20260115", Some(900_000))],
    );

    // The settings placeholder map keys the seed under the canonical genai
    // name the client rows use.
    let body = api.get("/api/v1/settings/model-context").await.ok();
    let seeded = &body["discovered"]["claude-opus-4-8"];
    assert_eq!(seeded["max_tokens"], 900_000);
    // Claude seeded thresholds cap at 400k (the standard rule gives 720k).
    assert_eq!(seeded["compact_threshold"], 400_000);

    // The dispatcher's per-turn config seeds off the dated snapshot too.
    let global = saturn::config::ContextConfig {
        max_tokens: 200_000,
        compact_threshold: 160_000,
        compact_tail_tokens: 30_000,
    };
    let eff = saturn::dispatcher::resolve_agent_context_config(
        "claude-opus-4-8",
        &std::collections::HashMap::new(),
        &state.discovered_models.read().unwrap().clone(),
        &global,
    );
    assert_eq!(eff.max_tokens, 900_000);
    assert_eq!(eff.compact_threshold, 400_000);
}

/// Dispatch pairs a blank-max threshold with the discovered window, so POST
/// accepts up to it and rejects past it instead of gating on the global max.
#[tokio::test]
async fn threshold_only_override_validates_against_discovered_window() {
    let (api, state) = app_as(Config::default(), "discovery-threshold").await;
    seed(&state, vec![discovered("claude-nova-1", Some(400_000))]);
    for (model, threshold, status, why) in [
        (
            "claude-nova-1",
            250_000,
            StatusCode::NO_CONTENT,
            "inside the discovered window",
        ),
        (
            "claude-nova-1",
            400_000,
            StatusCode::BAD_REQUEST,
            "past the discovered window",
        ),
        (
            "opus",
            250_000,
            StatusCode::BAD_REQUEST,
            "undiscovered models keep the global gate",
        ),
    ] {
        let body = json!({"model": model, "compact_threshold": threshold});
        let reply = api.post("/api/v1/settings/model-context", body).await;
        assert_eq!(reply.status, status, "{why}");
        if model == "claude-nova-1" && status == StatusCode::BAD_REQUEST {
            assert_eq!(reply.body["code"], "contradictory_override", "{why}");
        }
    }
}

#[tokio::test]
async fn gemini_fetch_namespaces_ids_and_follows_page_token() {
    let pages = vec![
        gemini_page(
            &[(
                "gemini-3.7-flash",
                "Gemini 3.7 Flash",
                1_000_000,
                &["generateContent"],
            )],
            Some("tok-2"),
        ),
        gemini_page(
            &[(
                "gemini-3.5-flash",
                "Gemini 3.5 Flash",
                900_000,
                &["generateContent"],
            )],
            None,
        ),
    ];
    let (url, server) = mock_api(GEMINI, 200, pages).await;

    let models = fetch_gemini_models(&url, "gk-test").await.unwrap();
    assert_eq!(
        requests(&server).await.len(),
        2,
        "must follow nextPageToken"
    );
    assert_eq!(models.len(), 2);
    // The id must be the dispatchable genai name.
    assert_eq!(models[0].id, "gemini::gemini-3.7-flash");
    assert_eq!(models[0].display_name, "Gemini 3.7 Flash");
    assert_eq!(models[0].provider, ProviderName::Gemini);
    assert_eq!(models[0].max_input_tokens, Some(1_000_000));
    assert_eq!(models[0].max_output_tokens, Some(64_000));
    assert_eq!(models[1].id, "gemini::gemini-3.5-flash");
}

#[tokio::test]
async fn gemini_fetch_keeps_only_agent_capable_models() {
    let body = gemini_page(
        &[
            ("gemini-3.7-flash", "Flash", 1_000_000, &["generateContent"]),
            // Declare generateContent but are not chat models.
            (
                "gemini-3.1-flash-image",
                "Image",
                32_000,
                &["generateContent"],
            ),
            ("gemini-3.1-flash-tts", "TTS", 32_000, &["generateContent"]),
            (
                "gemini-2.5-computer-use-preview",
                "CU",
                32_000,
                &["generateContent"],
            ),
            // Embeddings never declare generateContent.
            ("gemini-embedding-001", "Embed", 32_000, &["embedContent"]),
            // Gemma 4 has native function calling; Gemma 3 does not.
            ("gemma-4-31b-it", "Gemma 4", 256_000, &["generateContent"]),
            ("gemma-3-27b-it", "Gemma 3", 128_000, &["generateContent"]),
            ("codegemma-7b-it", "CodeGemma", 8_000, &["generateContent"]),
            // Video generation — declares generateContent, rejects tools.
            ("gemini-omni-flash", "Omni", 32_000, &["generateContent"]),
        ],
        None,
    );
    let (url, _server) = mock_api(GEMINI, 200, vec![body]).await;
    assert_eq!(
        fetched_ids(ProviderName::Gemini, &url).await,
        ["gemini::gemini-3.7-flash", "gemini::gemma-4-31b-it"],
        "only tool-capable chat models survive the filter"
    );
}

/// `tunedModels/…` ids aren't dispatchable as plain model names.
#[tokio::test]
async fn gemini_fetch_skips_non_models_collections() {
    let row = |name: &str| {
        json!({
            "name": name, "displayName": name, "inputTokenLimit": 1_000_000,
            "outputTokenLimit": 64_000, "supportedGenerationMethods": ["generateContent"],
        })
    };
    let body = json!({"models": [row("tunedModels/my-tune"), row("models/gemini-3.7-flash")]});
    let (url, _server) = mock_api(GEMINI, 200, vec![body.to_string()]).await;
    assert_eq!(
        fetched_ids(ProviderName::Gemini, &url).await,
        ["gemini::gemini-3.7-flash"]
    );
}

#[tokio::test]
async fn refresh_replaces_only_its_own_provider_slice() {
    let (url, _server) = mock_api(GEMINI, 200, vec![flash_page()]).await;
    // An Anthropic row already discovered; a Gemini refresh must not evict it.
    let anthropic_row = discovered("claude-nova-1", Some(500_000));
    let rig = Rig::seeded(vec![anthropic_row.clone()]).await;

    assert!(rig
        .refresh(ProviderName::Gemini, &url, "gk-test")
        .await
        .unwrap());
    let after = rig
        .assert_consistent("a restart must not resurrect the old set")
        .await;
    assert!(
        after.contains(&anthropic_row),
        "the sibling provider's rows must survive: {after:?}"
    );
    let fetched_row = after
        .iter()
        .find(|m| m.id == "gemini::gemini-3.7-flash")
        .expect("fetched row must land");
    // A mis-tagged provider makes the next refresh evict the wrong slice.
    assert_eq!(fetched_row.provider, ProviderName::Gemini);
}

/// A provider missing from any of the three lists is a silent no-op.
#[test]
fn discovery_covers_every_provider() {
    use saturn::model_discovery::{discovery_url, supports_discovery, DISCOVERY_PROVIDERS};
    let cfg = Config::default();
    for &p in DISCOVERY_PROVIDERS {
        assert!(
            supports_discovery(p),
            "{} must report supports_discovery",
            p.as_str()
        );
        assert!(
            discovery_url(&cfg, p).is_some(),
            "{} is in DISCOVERY_PROVIDERS but has no endpoint",
            p.as_str()
        );
    }
    for &p in ProviderName::all() {
        assert_eq!(
            supports_discovery(p),
            discovery_url(&cfg, p).is_some(),
            "{} disagrees between supports_discovery and discovery_url",
            p.as_str()
        );
    }
}

/// Two providers committing off one snapshot must not drop each other.
#[tokio::test]
async fn concurrent_refreshes_of_two_providers_keep_both_slices() {
    let nova = page(
        &[("claude-nova-1", "Claude Nova 1", 500_000)],
        false,
        "claude-nova-1",
    );
    let (a_url, _a) = mock_api(MODELS, 200, vec![nova]).await;
    let (g_url, _g) = mock_api(GEMINI, 200, vec![flash_page()]).await;
    let rig = Rig::new(Vec::new()).await;

    let (a_changed, g_changed) = tokio::join!(
        rig.refresh(ProviderName::Anthropic, &a_url, "sk-ant-test"),
        rig.refresh(ProviderName::Gemini, &g_url, "gk-test"),
    );
    assert!(
        a_changed.unwrap() && g_changed.unwrap(),
        "both refreshes must land"
    );
    let after = rig.assert_consistent("concurrent commits").await;
    for provider in [ProviderName::Anthropic, ProviderName::Gemini] {
        assert!(
            after.iter().any(|m| m.provider == provider),
            "{} slice lost to the concurrent commit: {after:?}",
            provider.as_str()
        );
    }
}

#[tokio::test]
async fn openai_fetch_namespaces_ids_with_one_row_per_wire() {
    // The duplicate id pins the in-fetch dedup guard.
    let body = openai_page(&["gpt-5.2", "o3", "gpt-5.2"]);
    let (url, _server) = mock_api(MODELS, 200, vec![body]).await;

    let models = fetch_openai_models(&url, "sk-oa-secret").await.unwrap();
    assert_eq!(models.len(), 4, "each id gets one row per supported wire");
    // The endpoint returns bare ids only, so no context metadata is seeded.
    assert_eq!(models[0].id, "openai::gpt-5.2");
    assert_eq!(models[0].display_name, "gpt-5.2");
    assert_eq!(models[0].provider, ProviderName::OpenAI);
    assert_eq!(models[0].max_input_tokens, None);
    assert_eq!(models[0].max_output_tokens, None);
    let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "openai::gpt-5.2",
            "openai_resp::gpt-5.2",
            "openai::o3",
            "openai_resp::o3"
        ]
    );
}

#[tokio::test]
async fn openai_fetch_keeps_only_agent_capable_models() {
    let body = openai_page(&[
        "gpt-5.2",
        "gpt-4o-mini",
        "o3",
        // Non-chat lines that still appear in the list.
        "whisper-1",
        "tts-1-hd",
        "gpt-4o-mini-tts",
        "dall-e-3",
        "gpt-image-1",
        "text-embedding-3-large",
        "omni-moderation-latest",
        "gpt-4o-audio-preview",
        "gpt-4o-realtime-preview",
        "gpt-4o-transcribe",
        "gpt-4o-search-preview",
        "gpt-3.5-turbo-instruct",
        "davinci-002",
        "babbage-002",
        "computer-use-preview",
        "sora-2",
        // Chat wire unsupported: no tool calls / Responses-API-only.
        "chatgpt-4o-latest",
        "gpt-5-chat-latest",
        "codex-mini-latest",
        "gpt-5.1-codex",
        "o1-mini",
        "o1-preview",
        "o1-pro",
        "gpt-5-pro",
        "o3-deep-research",
    ]);
    let (url, _server) = mock_api(MODELS, 200, vec![body]).await;
    assert_eq!(
        fetched_ids(ProviderName::OpenAI, &url).await,
        [
            "openai::gpt-5.2",
            "openai_resp::gpt-5.2",
            "openai::gpt-4o-mini",
            "openai_resp::gpt-4o-mini",
            "openai::o3",
            "openai_resp::o3",
            "openai_resp::gpt-5.1-codex",
        ],
        "Chat rows stay compatible while only documented families gain Responses rows"
    );
}

#[tokio::test]
async fn openai_responses_allowlist_has_conservative_family_boundaries() {
    let body = openai_page(&[
        "gpt-4.1-2025-04-14",
        "gpt-4o-2024-11-20",
        "o3-mini-2025-01-31",
        "o4-mini-2025-04-16",
        "gpt-5.3-codex",
        "gpt-3.5-turbo",
        "gpt-4-turbo",
        "o1",
        "o1-2024-12-17",
        "unknown-model",
        "ft:gpt-4o:org:model:id",
        "gpt-5-chat-latest",
        "codex-mini-latest",
    ]);
    let (url, _server) = mock_api(MODELS, 200, vec![body]).await;
    let ids = fetched_ids(ProviderName::OpenAI, &url).await;
    let listed = |id: &str| ids.iter().any(|listed| listed == id);
    for eligible in [
        "openai_resp::gpt-4.1-2025-04-14",
        "openai_resp::gpt-4o-2024-11-20",
        "openai_resp::o3-mini-2025-01-31",
        "openai_resp::o4-mini-2025-04-16",
        "openai_resp::gpt-5.3-codex",
    ] {
        assert!(listed(eligible), "missing {eligible}");
    }
    for unproven in [
        "openai_resp::gpt-3.5-turbo",
        "openai_resp::gpt-4-turbo",
        "openai_resp::gpt-5-pro",
        "openai_resp::o1",
        "openai_resp::o1-2024-12-17",
        "openai_resp::unknown-model",
        "openai_resp::ft:gpt-4o:org:model:id",
        "openai_resp::gpt-5-chat-latest",
        "openai_resp::codex-mini-latest",
    ] {
        assert!(!listed(unproven), "admitted {unproven}");
    }
    for compatible in [
        "openai::gpt-3.5-turbo",
        "openai::gpt-4-turbo",
        "openai::o1",
        "openai::unknown-model",
        "openai::ft:gpt-4o:org:model:id",
    ] {
        assert!(listed(compatible), "dropped {compatible}");
    }
}

#[tokio::test]
async fn openai_fetch_fails_on_malformed_body() {
    let (url, _server) = mock_api(MODELS, 200, vec!["{ not json".into()]).await;
    assert!(fetch_openai_models(&url, "sk-oa-test").await.is_err());
}

#[tokio::test]
async fn discovered_openai_names_select_the_real_genai_wire_path() {
    let server = MockServer::start().await;
    let responses = json!({
        "id": "resp_1", "status": "completed", "model": "gpt-5.2",
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "ok"}]}],
    });
    let chat = json!({
        "id": "chatcmpl_1", "object": "chat.completion", "created": 1, "model": "gpt-5.2",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop"}],
    });
    for (route, body) in [("/responses", responses), ("/chat/completions", chat)] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let client = crate::common::llm_client(&format!("{}/", server.uri()));

    let (models_url, _models) = mock_api(MODELS, 200, vec![openai_page(&["gpt-5.2"])]).await;
    let discovered = fetched_ids(ProviderName::OpenAI, &models_url).await;
    let pick = |id: &str| discovered.iter().find(|m| *m == id).unwrap().clone();
    for model in [
        pick("openai_resp::gpt-5.2"),
        pick("openai::gpt-5.2"),
        "openai::kimi-k3".into(),
    ] {
        client
            .exec_chat(&model, genai::chat::ChatRequest::from_user("hi"), None)
            .await
            .expect("mock OpenAI request should succeed");
    }
    let paths: Vec<String> = requests(&server)
        .await
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert_eq!(
        paths,
        ["/responses", "/chat/completions", "/chat/completions"]
    );
}

#[tokio::test]
async fn openai_refresh_preserves_chat_pins_and_adds_responses_selection() {
    let (url, _server) = mock_api(MODELS, 200, vec![openai_page(&["gpt-5.2"])]).await;
    let (api, state) = app_as(config_for(ProviderName::OpenAI, &url), "openai-pin-refresh").await;
    set_key(&state, ProviderName::OpenAI, "sk-oa-live");
    let pinned = listed(ProviderName::OpenAI, "openai::gpt-5.2", "gpt-5.2", None);
    state.discovered_models.write().unwrap().push(pinned);

    let body = json!({"title": "Pinned Chat", "model": "openai::gpt-5.2"});
    let created = api
        .post("/api/v1/agents", body)
        .await
        .is(StatusCode::CREATED);
    let agent_uri = format!("/api/v1/agents/{}", created["id"].as_str().unwrap());
    api.post(
        "/api/v1/settings/tier-models",
        json!({"normal": "openai::gpt-5.2"}),
    )
    .await
    .is(StatusCode::NO_CONTENT);
    api.post("/api/v1/provider-keys/openai/discover", json!({}))
        .await
        .ok();

    let models = models(&api).await;
    for id in ["openai::gpt-5.2", "openai_resp::gpt-5.2"] {
        let row = with_id(&models, id);
        let row = row.first().unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(row["dispatchable"], true, "{id} must remain selectable");
        assert_eq!(row["provider"], "openai");
    }
    assert_eq!(api.get(&agent_uri).await.ok()["model"], "openai::gpt-5.2");
    let tiers = api.get("/api/v1/settings/tier-models").await.ok();
    assert_eq!(tiers["normal"], "openai::gpt-5.2");
}

/// Registers a custom `openai_resp` provider with one `gpt-5.3-codex` model,
/// overlays it, and lists the same model as natively discovered.
async fn custom_codex_owner(state: &AppState, name: &str, url: &str, key: &str) -> String {
    let provider_id = db::insert_custom_provider(
        &state.pool,
        &state.credential_key,
        name,
        url,
        "openai_resp",
        Some(key),
    )
    .await
    .unwrap();
    db::insert_custom_model(&state.pool, &provider_id, "gpt-5.3-codex", name, None)
        .await
        .unwrap();
    provider_id
}

async fn overlay_custom_and_native_codex(state: &AppState) {
    let custom = db::list_custom_model_overrides(
        &state.pool,
        &state.credential_key,
        state.config.selfhost.codex_oauth,
    )
    .await
    .unwrap();
    saturn::config::overlay_custom_models(&mut state.models_overrides.write().unwrap(), custom);
    let native = listed(
        ProviderName::OpenAI,
        "openai_resp::gpt-5.3-codex",
        "gpt-5.3-codex",
        None,
    );
    seed(state, vec![native]);
}

#[tokio::test]
async fn custom_responses_owner_suppresses_native_row_and_keeps_endpoint_and_auth() {
    use wiremock::matchers::header;
    let server = MockServer::start().await;
    let reply = json!({
        "id": "resp_custom", "status": "completed", "model": "gpt-5.3-codex",
        "output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "custom"}]}],
    });
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer sk-custom"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .mount(&server)
        .await;

    let (api, state) = app_as(Config::default(), "custom-responses-owner").await;
    set_key(&state, ProviderName::OpenAI, "sk-native");
    custom_codex_owner(&state, "Custom Responses", &server.uri(), "sk-custom").await;
    overlay_custom_and_native_codex(&state).await;

    let body = json!({"title": "Custom-owned pin", "model": "openai_resp::gpt-5.3-codex"});
    let created = api
        .post("/api/v1/agents", body)
        .await
        .is(StatusCode::CREATED);
    let models = models(&api).await;
    let matching: Vec<_> = models
        .iter()
        .filter(|m| m["genai_name"] == "openai_resp::gpt-5.3-codex")
        .collect();
    assert_eq!(matching.len(), 1);
    assert_eq!(matching[0]["source"], "custom");
    assert_eq!(matching[0]["provider"], "custom");
    assert_eq!(matching[0]["dispatchable"], true);

    let client =
        saturn::config::build_client(state.models_overrides.clone(), state.provider_keys.clone());
    let response = client
        .exec_chat(
            "openai_resp::gpt-5.3-codex",
            genai::chat::ChatRequest::from_user("hi"),
            None,
        )
        .await
        .expect("the custom owner must keep endpoint and auth");
    assert_eq!(response.first_text(), Some("custom"));
    let requests = requests(&server).await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/responses");
    let agent_uri = format!("/api/v1/agents/{}", created["id"].as_str().unwrap());
    assert_eq!(
        api.get(&agent_uri).await.ok()["model"],
        "openai_resp::gpt-5.3-codex"
    );
}

#[tokio::test]
async fn disabled_managed_owner_suppresses_native_row_and_keeps_deny() {
    let mut cfg = Config::default();
    cfg.selfhost.codex_oauth = false;
    let (api, state) = app_as(cfg, "managed-responses-owner").await;
    set_key(&state, ProviderName::OpenAI, "sk-native");
    let url = "https://managed.example/backend/";
    let provider_id = custom_codex_owner(&state, "Managed Codex", url, "oauth-token").await;
    let sql = "UPDATE custom_providers SET managed_by = 'codex' WHERE id = ?";
    exec(&state.pool, sql, &[provider_id.as_str()]).await;
    overlay_custom_and_native_codex(&state).await;

    assert!(
        models(&api)
            .await
            .iter()
            .all(|m| m["genai_name"] != "openai_resp::gpt-5.3-codex"),
        "a withheld owner must not become a native, dispatchable model"
    );
    let resolver = saturn::config::build_service_target_resolver(
        state.models_overrides.clone(),
        state.provider_keys.clone(),
    );
    let original_endpoint = "https://api.openai.example/v1/";
    let target = genai::ServiceTarget {
        endpoint: genai::resolver::Endpoint::from_static(original_endpoint),
        auth: genai::resolver::AuthData::from_single("genai-default"),
        model: genai::ModelIden::new(
            genai::adapter::AdapterKind::OpenAIResp,
            "openai_resp::gpt-5.3-codex",
        ),
    };
    let resolved = match resolver {
        genai::resolver::ServiceTargetResolver::ResolverFn(fun) => fun.exec_fn(target).unwrap(),
        genai::resolver::ServiceTargetResolver::ResolverAsyncFn(_) => {
            panic!("Saturn installs the synchronous resolver")
        }
    };
    assert_eq!(resolved.endpoint.base_url(), original_endpoint);
    assert!(matches!(resolved.auth, genai::resolver::AuthData::None));
}

#[tokio::test]
async fn discover_endpoint_refreshes_synchronously_and_reports_change() {
    let (url, server) = mock_api(MODELS, 200, vec![openai_page(&["gpt-5.2"])]).await;
    let (api, state) = app_as(config_for(ProviderName::OpenAI, &url), "discover-endpoint").await;
    // Key set directly in state, so no background refresh races the endpoint.
    set_key(&state, ProviderName::OpenAI, "sk-oa-live");
    const DISCOVER: &str = "/api/v1/provider-keys/openai/discover";

    assert_eq!(api.post(DISCOVER, json!({})).await.ok()["changed"], true);
    assert_eq!(requests(&server).await.len(), 1);
    // Synchronous: the discovered row is visible immediately, no polling.
    let models = models(&api).await;
    let row = with_id(&models, "openai::gpt-5.2")[0];
    assert_eq!(row["source"], "discovered");
    assert_eq!(row["dispatchable"], true);
    assert_eq!(
        api.post(DISCOVER, json!({})).await.ok()["changed"],
        false,
        "identical rerun reports no change"
    );
}

/// 404 (not 400) for every keyless discovery provider pins their eligibility.
#[tokio::test]
async fn discover_endpoint_rejects_unsupported_unknown_and_keyless_providers() {
    let (api, state) = app_as(Config::default(), "discover-reject").await;
    set_key(&state, ProviderName::Groq, "gq-test");
    for (provider, status, code) in [
        (
            "groq",
            StatusCode::BAD_REQUEST,
            Some("discovery_unsupported"),
        ),
        (
            "frobnicator",
            StatusCode::BAD_REQUEST,
            Some("invalid_provider"),
        ),
        ("anthropic", StatusCode::NOT_FOUND, None),
        ("gemini", StatusCode::NOT_FOUND, None),
        ("openai", StatusCode::NOT_FOUND, None),
        ("deepseek", StatusCode::NOT_FOUND, None),
    ] {
        let uri = format!("/api/v1/provider-keys/{provider}/discover");
        let reply = api.post(&uri, json!({})).await;
        assert_eq!(reply.status, status, "{provider}");
        if let Some(code) = code {
            assert_eq!(reply.body["code"], code, "{provider}");
        }
    }
}

#[tokio::test]
async fn discover_endpoint_surfaces_upstream_failure() {
    let (url, _server) = mock_api(MODELS, 500, vec!["{}".into()]).await;
    let (api, state) = app_as(
        config_for(ProviderName::OpenAI, &url),
        "discover-upstream-fail",
    )
    .await;
    set_key(&state, ProviderName::OpenAI, "sk-oa-bad");
    api.post("/api/v1/provider-keys/openai/discover", json!({}))
        .await
        .code(StatusCode::BAD_GATEWAY, "discovery_failed");
}

#[tokio::test]
async fn deepseek_fetch_namespaces_ids_in_a_single_request() {
    let body = deepseek_page(&["deepseek-chat", "deepseek-reasoner"]);
    let (url, server) = mock_api(MODELS, 200, vec![body]).await;

    let models = fetch_deepseek_models(&url, "sk-ds-test").await.unwrap();
    assert_eq!(
        requests(&server).await.len(),
        1,
        "OpenAI-shaped list is unpaginated — one request is the whole list"
    );
    assert_eq!(models.len(), 2);
    // The id must be the dispatchable genai name.
    assert_eq!(models[0].id, "deepseek::deepseek-chat");
    assert_eq!(models[0].display_name, "deepseek-chat");
    assert_eq!(models[0].provider, ProviderName::DeepSeek);
    // DeepSeek's list exposes no token limits; context config falls back to
    // the global `[context]` section rather than a fabricated window.
    assert_eq!(models[0].max_input_tokens, None);
    assert_eq!(models[0].max_output_tokens, None);
    assert_eq!(models[1].id, "deepseek::deepseek-reasoner");
}

#[tokio::test]
async fn refresh_records_discovery_time_new_marks_and_seen_ids() {
    let body = page(
        &[
            ("claude-nova-1", "Claude Nova 1", 500_000),
            ("claude-old", "Claude Old", 200_000),
        ],
        false,
        "claude-old",
    );
    let (url, _server) = mock_api(MODELS, 200, vec![body]).await;
    let rig = Rig::new(vec![
        discovered("claude-old", Some(200_000)),
        discovered("claude-gone", Some(100_000)),
        discovered("claude-haiku-4-5-20251001", Some(200_000)),
    ])
    .await;
    for _ in 0..2 {
        rig.refresh(ProviderName::Anthropic, &url, "sk-ant-test")
            .await
            .unwrap();
    }
    let meta = db::get_discovery_meta(&rig.pool).await.unwrap();
    let meta = &meta["anthropic"];
    assert!(meta.discovered_at > 0);
    assert_eq!(
        meta.new_models,
        ["claude-nova-1"],
        "unchanged rerun keeps marks"
    );
    assert_eq!(
        meta.retired(&["claude-nova-1".into(), "claude-old".into()]),
        ["claude-haiku-4-5-20251001"],
        "only unlisted ids a built-in row names stay remembered"
    );
}

const CATALOG: &str = "/api/v1/provider-keys/anthropic/models";

#[tokio::test]
async fn provider_catalog_flags_models_and_hiding_filters_get_models() {
    let (api, state) = app_as(Config::default(), "catalog").await;
    set_key(&state, ProviderName::Anthropic, "sk-ant-test");
    seed(
        &state,
        vec![
            discovered("claude-nova-1", Some(500_000)),
            discovered("claude-opus-4-8", Some(300_000)),
        ],
    );
    let unlisted = saturn::config::BUILTIN_MODELS
        .iter()
        .find(|m| m.provider == ProviderName::Anthropic && m.id != "claude-opus-4-8")
        .unwrap()
        .id;
    let mut meta = db::DiscoveryMetaMap::new();
    meta.insert(
        "anthropic".into(),
        saturn::model_discovery::DiscoveryMeta {
            discovered_at: 1_700_000_000,
            new_models: vec!["claude-nova-1".into()],
            seen: vec!["claude-nova-1".into(), unlisted.into()],
            ..Default::default()
        },
    );
    db::set_discovery_meta(&state.pool, &meta).await.unwrap();

    let body = api.get(CATALOG).await.ok();
    assert_eq!(body["discovered_at"], 1_700_000_000);
    assert_eq!(body["discovery"], true);
    let row = |body: &Value, id: &str| {
        let rows = body["models"].as_array().unwrap();
        let found = rows.iter().find(|m| m["id"] == id).cloned();
        found.unwrap_or_else(|| panic!("{id} missing"))
    };
    let flags = |row: Value, keys: &[&str]| -> Vec<Value> {
        keys.iter().map(|key| row[*key].clone()).collect()
    };
    let nova = row(&body, "claude-nova-1");
    assert_eq!(
        flags(nova, &["listed", "new", "hidden"]),
        [true, true, false]
    );
    let opus = row(&body, "claude-opus-4-8");
    assert_eq!(flags(opus, &["listed", "new"]), [true, false]);
    let old = row(&body, unlisted);
    assert_eq!(flags(old, &["listed", "retired"]), [false, true]);
    assert!(body["models"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["id"] != "kimi-k2.6"));

    let hide = json!({"hide": ["claude-nova-1", "claude-opus-4-8"]});
    let body = api.put(CATALOG, hide).await.ok();
    assert_eq!(row(&body, "claude-nova-1")["hidden"], true);
    state.tiers.write().unwrap().cheap_alias = "claude-opus-4-8".into();
    let models = models(&api).await;
    assert!(
        with_id(&models, "claude-nova-1").is_empty(),
        "hidden model must leave pickers"
    );
    assert!(
        !with_id(&models, "claude-opus-4-8").is_empty(),
        "a tier's hidden model stays listed"
    );

    for invalid in [
        json!({"hide": ["kimi-k2.6"]}),
        json!({"hide": ["claude-nova-1"], "show": ["claude-nova-1"]}),
    ] {
        let status = api.put(CATALOG, invalid.clone()).await.status;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    }
    api.put(CATALOG, json!({"show": ["claude-nova-1"]})).await;
    assert!(!with_id(&self::models(&api).await, "claude-nova-1").is_empty());
}

#[tokio::test]
async fn hiding_keeps_unlisted_hidden_ids_caps_edits_and_stays_dispatchable() {
    let (api, state) = app_as(Config::default(), "hide").await;
    set_key(&state, ProviderName::Anthropic, "sk-ant-test");
    let mut hidden = db::HiddenModels::new();
    hidden.insert("anthropic".into(), vec!["claude-stale".into()]);
    db::set_hidden_models(&state.pool, &hidden).await.unwrap();

    let hide = json!({"hide": ["claude-opus-4-8", "claude-opus-4-8"]});
    api.put(CATALOG, hide).await.ok();
    let stored = db::get_hidden_models(&state.pool).await.unwrap();
    assert_eq!(
        stored["anthropic"],
        ["claude-stale", "claude-opus-4-8"],
        "a save keeps hidden ids the catalog no longer lists, deduplicated"
    );

    let resolved = state.config.resolve_model("claude-opus-4-8");
    let overrides = state.models_overrides.read().unwrap().clone();
    assert!(
        saturn::executor::check_provider_key_required(&resolved, &state.provider_keys, &overrides)
            .is_none(),
        "a hidden model stays dispatchable for pinned agents and tiers"
    );

    let many: Vec<String> = (0..5_001).map(|n| format!("m{n}")).collect();
    api.put(CATALOG, json!({"show": many}))
        .await
        .is(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn tier_heal_never_repoints_onto_a_hidden_model() {
    let (_api, state) = app_as(Config::default(), "tier-heal").await;
    set_key(&state, ProviderName::Anthropic, "sk-ant-test");
    db::set_setting(&state.pool, db::TIER_KEY_CHEAP, "kimi-k2.6")
        .await
        .unwrap();
    let mut hidden = db::HiddenModels::new();
    hidden.insert("anthropic".into(), vec!["claude-haiku-4-5".into()]);
    db::set_hidden_models(&state.pool, &hidden).await.unwrap();
    saturn::api::heal_broken_tiers(&state).await;
    let cheap = db::get_setting(&state.pool, db::TIER_KEY_CHEAP)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(cheap, "kimi-k2.6", "the broken tier healed");
    assert_ne!(cheap, "claude-haiku-4-5", "but not onto the hidden model");
}

#[tokio::test]
async fn builtin_discovery_reports_reach_media_decisions() {
    // platform.claude.com list-models: capabilities.{image,pdf}_input.supported.
    let anthropic = json!({"data": [
        {"id": "claude-opus-4-8", "display_name": "Claude Opus 4.8",
         "capabilities": {"image_input": {"supported": false},
                          "pdf_input": {"supported": true}}},
        {"id": "claude-quiet-1", "display_name": "Claude Quiet 1", "capabilities": null},
    ], "has_more": false, "last_id": "claude-quiet-1"});
    // api-docs.deepseek.com list-models: data[].input_modalities.
    let deepseek = json!({"object": "list", "data": [
        {"id": "deepseek-v4-pro", "object": "model", "owned_by": "deepseek",
         "input_modalities": ["text", "image"], "output_modalities": ["text"]},
    ]});
    let (url, _a) = mock_api(MODELS, 200, vec![anthropic.to_string()]).await;
    let (ds_url, _d) = mock_api(MODELS, 200, vec![deepseek.to_string()]).await;
    let rig = Rig::new(Vec::new()).await;
    rig.refresh(ProviderName::Anthropic, &url, "sk-ant-test")
        .await
        .unwrap();
    rig.refresh(ProviderName::DeepSeek, &ds_url, "sk-ds-test")
        .await
        .unwrap();

    let mut config = config_for(ProviderName::Anthropic, &url);
    config.discovery.deepseek_models_url = ds_url.clone();
    let inputs = saturn::config::MediaInputs::load(&rig.pool, &config)
        .await
        .unwrap();
    // The real map: namespaced built-ins such as deepseek::* own entries.
    let map = saturn::config::build_models_overrides(&config.merged_models());
    assert!(map.contains_key("deepseek::deepseek-v4-pro"));
    let opus = inputs.target(&map, "claude-opus-4-8");
    assert!(!saturn::media_capabilities::supports_images(opus));
    assert!(saturn::media_capabilities::supports_native(
        opus,
        "application/pdf"
    ));
    assert!(inputs.target(&map, "claude-quiet-1").reported.is_unset());
    let pro = inputs.target(&map, "deepseek::deepseek-v4-pro");
    assert!(saturn::media_capabilities::supports_images(pro));
    assert_eq!(
        saturn::media_capabilities::effective_modalities(pro)[0].source,
        saturn::media_capabilities::ModalitySource::Discovered
    );
    assert!(
        !saturn::media_capabilities::supports_images("deepseek::deepseek-v4-pro"),
        "the built-in table alone references images for this model"
    );

    config.discovery.deepseek_models_url = "https://elsewhere.invalid/v1/models".into();
    let moved = saturn::config::MediaInputs::load(&rig.pool, &config)
        .await
        .unwrap();
    let pro = moved.target(&map, "deepseek::deepseek-v4-pro");
    assert!(pro.reported.is_unset(), "a report binds to its listing URL");
}

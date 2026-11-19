//! Reconcile-on-read: converge local GitHub rows to GitHub's own state.
//!
//! Every status fetch runs one pass (cached ~60s): probe the App, refresh its
//! owner, list installations, then adopt/clear/refresh the singleton
//! installation row. Only definitive GitHub answers mutate anything — a
//! transient failure serves last-known DB state flagged `stale`.

use crate::db;
use crate::events::{self, SystemEvent};
use crate::github_app::{self, AppCreds, AppProbe, InstallationSummary, PatProbe};
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

pub const RECONCILE_TTL_SECS: i64 = 60;

/// Result of one reconcile pass; cheap to clone, cached in [`ReconcileCache`].
#[derive(Debug, Clone, Default)]
pub struct ReconcileSnapshot {
    /// `GET /app` returned a definitive 401/404 — App gone on GitHub.
    /// The App row is NEVER auto-cleared on this signal (401 also means
    /// bad key); the UI offers explicit cleanup instead.
    pub app_unreachable: bool,
    /// GitHub unreachable or ambiguous — DB state served as-is.
    pub stale: bool,
    /// Fresh owner from `GET /app` (covers config Apps with no DB row).
    pub owner_login: Option<String>,
    /// The stored installation is suspended on GitHub.
    pub suspended: bool,
    /// Live installations needing an explicit pick (none stored, several live).
    pub candidates: Vec<InstallationSummary>,
    pub fetched_at: i64,
}

/// Process-lifetime snapshot cache. The lock is held across the reconcile
/// pass so a concurrent status burst collapses to one GitHub round-trip
/// (same single-flight pattern as `GithubTokenCache::get_or_mint`).
#[derive(Clone, Default)]
pub struct ReconcileCache {
    inner: Arc<Mutex<Option<ReconcileSnapshot>>>,
}

impl ReconcileCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached snapshot within TTL unless `force`; else run one live pass.
    pub async fn get(
        &self,
        pool: &SqlitePool,
        creds: &AppCreds,
        events: &broadcast::Sender<SystemEvent>,
        force: bool,
    ) -> ReconcileSnapshot {
        self.get_at(pool, creds, events, force, github_app::now_secs())
            .await
    }

    /// `get` with an injectable clock so TTL behavior is unit-testable.
    pub(crate) async fn get_at(
        &self,
        pool: &SqlitePool,
        creds: &AppCreds,
        events: &broadcast::Sender<SystemEvent>,
        force: bool,
        now: i64,
    ) -> ReconcileSnapshot {
        let mut guard = self.inner.lock().await;
        if !force {
            if let Some(s) = guard.as_ref() {
                if now - s.fetched_at < RECONCILE_TTL_SECS {
                    return s.clone();
                }
            }
        }
        let snap = reconcile_once(pool, creds, events, now).await;
        *guard = Some(snap.clone());
        snap
    }

    /// Drop the snapshot; mutating routes call this so the next status is live.
    pub async fn invalidate(&self) {
        *self.inner.lock().await = None;
    }
}

/// Result of one PAT probe; cached in [`PatReconcileCache`].
#[derive(Debug, Clone, Default)]
pub struct PatSnapshot {
    /// `GET /user` returned a definitive 401 — token expired/revoked. The
    /// PAT row is NEVER auto-cleared; the UI offers explicit replacement.
    pub invalid: bool,
    /// GitHub unreachable or ambiguous — DB state served as-is.
    pub stale: bool,
    /// Fresh token-owner login when the probe succeeded.
    pub login: Option<String>,
    pub fetched_at: i64,
}

/// Process-lifetime PAT-probe cache, mirroring [`ReconcileCache`]'s TTL +
/// single-flight semantics.
#[derive(Clone, Default)]
pub struct PatReconcileCache {
    inner: Arc<Mutex<Option<PatSnapshot>>>,
}

impl PatReconcileCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached snapshot within TTL unless `force`; else run one live probe.
    pub async fn get(
        &self,
        pool: &SqlitePool,
        api_base: &str,
        token: &str,
        force: bool,
    ) -> PatSnapshot {
        self.get_at(pool, api_base, token, force, github_app::now_secs())
            .await
    }

    /// `get` with an injectable clock so TTL behavior is unit-testable.
    pub(crate) async fn get_at(
        &self,
        pool: &SqlitePool,
        api_base: &str,
        token: &str,
        force: bool,
        now: i64,
    ) -> PatSnapshot {
        let mut guard = self.inner.lock().await;
        if !force {
            if let Some(s) = guard.as_ref() {
                if now - s.fetched_at < RECONCILE_TTL_SECS {
                    return s.clone();
                }
            }
        }
        let snap = pat_probe_once(pool, api_base, token, now).await;
        *guard = Some(snap.clone());
        snap
    }

    /// Drop the snapshot; mutating routes call this so the next status is live.
    pub async fn invalidate(&self) {
        *self.inner.lock().await = None;
    }
}

/// One probe: validate the token, refresh the stored owner identity on drift.
async fn pat_probe_once(pool: &SqlitePool, api_base: &str, token: &str, now: i64) -> PatSnapshot {
    let mut snap = PatSnapshot {
        fetched_at: now,
        ..Default::default()
    };
    match github_app::fetch_pat_user(api_base, token).await {
        PatProbe::Valid(ident) => {
            if let Ok(Some(row)) = db::get_github_pat(pool).await {
                if row.login != ident.login || row.user_id != ident.user_id {
                    if let Err(e) =
                        db::update_github_pat_identity(pool, &ident.login, ident.user_id).await
                    {
                        tracing::error!("GitHub PAT reconcile: identity update failed: {e}");
                    }
                }
            }
            snap.login = Some(ident.login);
        }
        PatProbe::Invalid => snap.invalid = true,
        PatProbe::Indeterminate(e) => {
            tracing::warn!("GitHub PAT reconcile: probe inconclusive: {e}");
            snap.stale = true;
        }
    }
    snap
}

/// One pass: probe the App, refresh owner, converge the installation row.
/// DB writes happen only on definitive GitHub answers and are idempotent;
/// SSE fires only on actual transitions so refetch loops converge.
async fn reconcile_once(
    pool: &SqlitePool,
    creds: &AppCreds,
    events: &broadcast::Sender<SystemEvent>,
    now: i64,
) -> ReconcileSnapshot {
    let mut snap = ReconcileSnapshot {
        fetched_at: now,
        ..Default::default()
    };

    let info = match github_app::fetch_app(creds, now).await {
        AppProbe::Gone => {
            snap.app_unreachable = true;
            return snap;
        }
        AppProbe::Indeterminate(e) => {
            tracing::warn!("GitHub reconcile: app probe inconclusive: {e}");
            snap.stale = true;
            return snap;
        }
        AppProbe::Live(info) => info,
    };
    snap.owner_login = info.owner_login.clone();
    if info.slug != creds.slug {
        tracing::warn!(
            stored = %creds.slug,
            live = %info.slug,
            "GitHub App slug drifted (renamed/transferred); bot identity may be stale"
        );
    }
    // App transfer: refresh the owner captured at provision time.
    if let Ok(Some(app_row)) = db::get_github_app(pool).await {
        if app_row.owner_login != info.owner_login {
            if let Err(e) =
                db::update_github_app_owner_login(pool, info.owner_login.as_deref()).await
            {
                tracing::error!("GitHub reconcile: owner update failed: {e}");
            }
        }
    }

    let live = match github_app::list_app_installations(creds, now).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("GitHub reconcile: installation list failed: {e}");
            snap.stale = true;
            return snap;
        }
    };

    let stored = match db::get_github_installation(pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("GitHub reconcile: installation read failed: {e}");
            snap.stale = true;
            return snap;
        }
    };

    match stored {
        Some(inst) => match live
            .iter()
            .find(|l| l.installation_id == inst.installation_id)
        {
            Some(l) => {
                snap.suspended = l.suspended;
                let changed = l.account_login != inst.account_login
                    || l.account_type != inst.account_type
                    || l.repository_selection != inst.repository_selection;
                if changed {
                    if let Err(e) = db::update_github_installation_meta(
                        pool,
                        &l.account_login,
                        l.account_type.as_deref(),
                        l.repository_selection.as_deref(),
                    )
                    .await
                    {
                        tracing::error!("GitHub reconcile: installation refresh failed: {e}");
                    }
                }
            }
            // Absent from the authenticated list — uninstalled on GitHub.
            None => {
                if let Err(e) = db::clear_github_installation(pool).await {
                    tracing::error!("GitHub reconcile: installation clear failed: {e}");
                    snap.stale = true;
                } else {
                    events::emit(events, SystemEvent::GithubDisconnected { by_user_id: None });
                }
            }
        },
        None => match live.len() {
            0 => {}
            // Sole live installation: adopt it without any callback round-trip
            // (covers installs done directly on github.com).
            1 => adopt(pool, creds, events, &live[0], now, &mut snap).await,
            _ => snap.candidates = live,
        },
    }
    snap
}

/// Adopt a GitHub-side installation as the singleton row. Failure is
/// non-fatal — the next reconcile pass retries.
async fn adopt(
    pool: &SqlitePool,
    creds: &AppCreds,
    events: &broadcast::Sender<SystemEvent>,
    summary: &InstallationSummary,
    now: i64,
    snap: &mut ReconcileSnapshot,
) {
    let meta = match github_app::fetch_installation(creds, summary.installation_id, now).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("GitHub reconcile: adoption fetch failed: {e}");
            snap.stale = true;
            return;
        }
    };
    let bot_login = format!("{}[bot]", meta.app_slug);
    // Whoever set up the App manages an installation adopted for it; an
    // unreadable App row must not adopt it as unmanaged.
    let app = match db::get_github_app(pool).await {
        Ok(app) => app,
        Err(e) => {
            tracing::warn!("GitHub reconcile: App read failed; adoption skipped this pass: {e}");
            snap.stale = true;
            return;
        }
    };
    match db::save_github_installation(
        pool,
        summary.installation_id,
        &meta.account_login,
        meta.account_type.as_deref(),
        &meta.app_slug,
        &bot_login,
        meta.bot_user_id,
        meta.repository_selection.as_deref(),
        app.and_then(|app| app.connected_by_user_id).as_deref(),
    )
    .await
    {
        Ok(conn) => {
            snap.suspended = summary.suspended;
            events::emit(
                events,
                SystemEvent::GithubConnected {
                    github_login: conn.account_login,
                    by_user_id: None,
                },
            );
        }
        Err(e) => {
            tracing::error!("GitHub reconcile: adoption save failed: {e}");
            snap.stale = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::github_app::test_support::TEST_KEY;

    fn creds_for(mock_uri: &str) -> AppCreds {
        AppCreds {
            app_id: "123456".into(),
            slug: "saturn-app".into(),
            private_key_pem: TEST_KEY.into(),
            api_base: mock_uri.to_string(),
            github_base: "https://github.com".into(),
        }
    }

    async fn empty_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::DatabaseConfig {
            path: dir.path().join("t.db").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let pool = crate::create_pool(&cfg).await.unwrap();
        crate::run_migrations(&pool).await.unwrap();
        (dir, pool)
    }

    fn chan() -> broadcast::Sender<SystemEvent> {
        broadcast::channel(16).0
    }

    #[tokio::test]
    async fn pat_ttl_serves_cached_then_expires_and_classifies_stale() {
        let server = MockServer::start().await;
        // Two upstream probes expected: t=0 (miss) and t=TTL (expired).
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2)
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        let cache = PatReconcileCache::new();
        let snap = cache.get_at(&pool, &server.uri(), "ghp_x", false, 0).await;
        assert!(snap.stale, "5xx probe must classify as stale, not invalid");
        assert!(!snap.invalid);
        cache
            .get_at(&pool, &server.uri(), "ghp_x", false, RECONCILE_TTL_SECS - 1)
            .await;
        cache
            .get_at(&pool, &server.uri(), "ghp_x", false, RECONCILE_TTL_SECS)
            .await;
    }

    #[tokio::test]
    async fn pat_force_bypasses_ttl_and_invalidate_drops_snapshot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(ResponseTemplate::new(401))
            .expect(3)
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        let cache = PatReconcileCache::new();
        let snap = cache.get_at(&pool, &server.uri(), "ghp_x", false, 0).await;
        assert!(snap.invalid, "definitive 401 must classify as invalid");
        assert!(!snap.stale);
        cache.get_at(&pool, &server.uri(), "ghp_x", true, 1).await;
        cache.invalidate().await;
        cache.get_at(&pool, &server.uri(), "ghp_x", false, 2).await;
    }

    #[tokio::test]
    async fn ttl_serves_cached_then_expires() {
        let server = MockServer::start().await;
        // Two upstream probes expected: t=0 (miss) and t=TTL (expired).
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(500))
            .expect(2)
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        let creds = creds_for(&server.uri());
        let cache = ReconcileCache::new();
        let tx = chan();
        cache.get_at(&pool, &creds, &tx, false, 0).await;
        cache
            .get_at(&pool, &creds, &tx, false, RECONCILE_TTL_SECS - 1)
            .await;
        cache
            .get_at(&pool, &creds, &tx, false, RECONCILE_TTL_SECS)
            .await;
    }

    #[tokio::test]
    async fn force_bypasses_ttl_and_invalidate_drops_snapshot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(500))
            .expect(3)
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        let creds = creds_for(&server.uri());
        let cache = ReconcileCache::new();
        let tx = chan();
        cache.get_at(&pool, &creds, &tx, false, 0).await;
        cache.get_at(&pool, &creds, &tx, true, 1).await;
        cache.invalidate().await;
        cache.get_at(&pool, &creds, &tx, false, 2).await;
    }

    #[tokio::test]
    async fn gone_app_never_mutates_rows() {
        let _serial = crate::github_app::test_support::clock_lock().lock().await;
        crate::github_app::test_support::set_clock_offset(0);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        db::save_github_installation(
            &pool,
            42,
            "acme-org",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();
        let creds = creds_for(&server.uri());
        let tx = chan();
        let snap = ReconcileCache::new()
            .get_at(&pool, &creds, &tx, true, 0)
            .await;
        assert!(snap.app_unreachable);
        assert!(!snap.stale);
        // Ambiguous 401 (deleted vs bad key): the row must survive.
        assert!(db::get_github_installation(&pool).await.unwrap().is_some());
        crate::github_app::test_support::set_clock_offset(0);
    }

    #[tokio::test]
    async fn skewed_clock_401_does_not_report_app_gone() {
        let _serial = crate::github_app::test_support::clock_lock().lock().await;
        crate::github_app::test_support::set_clock_offset(0);
        let now = 1_700_000_000;
        let server = MockServer::start().await;
        // Skewed-clock 401 (Date reveals GitHub's clock), then the live App.
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(
                ResponseTemplate::new(401).insert_header(
                    "date",
                    chrono::DateTime::from_timestamp(now + 600, 0)
                        .unwrap()
                        .to_rfc2822()
                        .as_str(),
                ),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "slug": "saturn-app",
                "owner": { "login": "acme" },
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/app/installations"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                    "id": 42,
                    "account": { "login": "acme-org", "type": "Organization" },
                    "repository_selection": "all",
                }])),
            )
            .mount(&server)
            .await;
        let (_d, pool) = empty_pool().await;
        db::save_github_installation(
            &pool,
            42,
            "acme-org",
            Some("Organization"),
            "saturn-app",
            "saturn-app[bot]",
            Some(1),
            Some("all"),
            None,
        )
        .await
        .unwrap();
        let creds = creds_for(&server.uri());
        let tx = chan();
        let snap = ReconcileCache::new()
            .get_at(&pool, &creds, &tx, true, now)
            .await;
        assert!(
            !snap.app_unreachable,
            "clock-skew 401 must not read as App-gone"
        );
        assert!(!snap.stale);
        assert!(db::get_github_installation(&pool).await.unwrap().is_some());
        crate::github_app::test_support::set_clock_offset(0);
    }
}

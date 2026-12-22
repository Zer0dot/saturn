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
}

/// Process-lifetime snapshot cache stamped with its fetch time. The lock is
/// held across the refresh so a status burst collapses to one round-trip.
#[derive(Clone, Default)]
pub struct TtlCache<T> {
    inner: Arc<Mutex<Option<(i64, T)>>>,
}

impl<T: Clone + Default> TtlCache<T> {
    pub fn new() -> Self {
        Self::default()
    }

    async fn get_or_refresh(
        &self,
        force: bool,
        now: i64,
        refresh: impl std::future::Future<Output = T>,
    ) -> T {
        let mut guard = self.inner.lock().await;
        if let Some((fetched_at, snap)) = guard.as_ref() {
            if !force && now - fetched_at < RECONCILE_TTL_SECS {
                return snap.clone();
            }
        }
        let snap = refresh.await;
        *guard = Some((now, snap.clone()));
        snap
    }

    /// Drop the snapshot; mutating routes call this so the next status is live.
    pub async fn invalidate(&self) {
        *self.inner.lock().await = None;
    }
}

pub type ReconcileCache = TtlCache<ReconcileSnapshot>;
pub type PatReconcileCache = TtlCache<PatSnapshot>;

impl ReconcileCache {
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

    /// `get` with an injectable clock.
    pub(crate) async fn get_at(
        &self,
        pool: &SqlitePool,
        creds: &AppCreds,
        events: &broadcast::Sender<SystemEvent>,
        force: bool,
        now: i64,
    ) -> ReconcileSnapshot {
        self.get_or_refresh(force, now, reconcile_once(pool, creds, events, now))
            .await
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
}

impl PatReconcileCache {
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

    /// `get` with an injectable clock.
    pub(crate) async fn get_at(
        &self,
        pool: &SqlitePool,
        api_base: &str,
        token: &str,
        force: bool,
        now: i64,
    ) -> PatSnapshot {
        self.get_or_refresh(force, now, pat_probe_once(pool, api_base, token))
            .await
    }
}

/// One probe: validate the token, refresh the stored owner identity on drift.
async fn pat_probe_once(pool: &SqlitePool, api_base: &str, token: &str) -> PatSnapshot {
    let mut snap = PatSnapshot::default();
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
    let mut snap = ReconcileSnapshot::default();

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
    use crate::github_app::test_support::{app_creds, clock_lock, set_clock_offset};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TTL: i64 = RECONCILE_TTL_SECS;

    /// `expect` GETs of `route` answering `status`.
    async fn probe_server(route: &str, status: u16, expect: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status))
            .expect(expect)
            .mount(&server)
            .await;
        server
    }

    async fn save_installation(pool: &SqlitePool) {
        db::save_github_installation(
            pool,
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
    }

    #[tokio::test]
    async fn ttl_cache_refreshes_on_miss_expiry_force_and_invalidate() {
        let cache = TtlCache::<u32>::new();
        let calls = std::cell::Cell::new(0);
        let get = |force, now| {
            cache.get_or_refresh(force, now, async {
                calls.set(calls.get() + 1);
                calls.get()
            })
        };
        for (force, now, want) in [
            (false, 0, 1),
            (false, TTL - 1, 1),
            (false, TTL, 2),
            (true, TTL + 1, 3),
            (false, TTL + 2, 3),
        ] {
            assert_eq!(get(force, now).await, want, "force={force} now={now}");
        }
        cache.invalidate().await;
        assert_eq!(get(false, TTL + 2).await, 4);
    }

    /// Each cache makes three of these passes live: miss, forced, expired.
    #[tokio::test]
    async fn probes_classify_5xx_as_stale_and_401_as_invalid() {
        let passes = [(false, 0), (false, TTL - 1), (true, 1), (false, TTL + 1)];
        let pool = crate::test_support::pool().await;
        for (status, stale, invalid) in [(500, true, false), (401, false, true)] {
            let server = probe_server("/user", status, 3).await;
            let (cache, uri) = (PatReconcileCache::new(), server.uri());
            for (force, now) in passes {
                let snap = cache.get_at(&pool, &uri, "ghp_x", force, now).await;
                assert_eq!((snap.stale, snap.invalid), (stale, invalid), "{status}");
            }
        }

        let server = probe_server("/app", 500, 3).await;
        let (cache, creds) = (ReconcileCache::new(), app_creds(&server.uri()));
        let tx = broadcast::channel(16).0;
        for (force, now) in passes {
            let snap = cache.get_at(&pool, &creds, &tx, force, now).await;
            assert!(snap.stale && !snap.app_unreachable);
        }
    }

    /// An ambiguous 401 (deleted vs bad key) must leave the row in place.
    #[tokio::test]
    async fn gone_app_never_mutates_rows() {
        let _serial = clock_lock().lock().await;
        set_clock_offset(0);
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let pool = crate::test_support::pool().await;
        save_installation(&pool).await;
        let creds = app_creds(&server.uri());
        let snap = ReconcileCache::new()
            .get_at(&pool, &creds, &broadcast::channel(16).0, true, 0)
            .await;
        assert!(snap.app_unreachable);
        assert!(!snap.stale);
        assert!(db::get_github_installation(&pool).await.unwrap().is_some());
        set_clock_offset(0);
    }

    #[tokio::test]
    async fn skewed_clock_401_does_not_report_app_gone() {
        let _serial = clock_lock().lock().await;
        set_clock_offset(0);
        let now = 1_700_000_000;
        let server = MockServer::start().await;
        // Skewed-clock 401 (Date reveals GitHub's clock), then the live App.
        let github_date = chrono::DateTime::from_timestamp(now + 600, 0).unwrap();
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("date", github_date.to_rfc2822().as_str()),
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
        let pool = crate::test_support::pool().await;
        save_installation(&pool).await;
        let creds = app_creds(&server.uri());
        let snap = ReconcileCache::new()
            .get_at(&pool, &creds, &broadcast::channel(16).0, true, now)
            .await;
        assert!(
            !snap.app_unreachable,
            "clock-skew 401 must not read as App-gone"
        );
        assert!(!snap.stale);
        assert!(db::get_github_installation(&pool).await.unwrap().is_some());
        set_clock_offset(0);
    }
}

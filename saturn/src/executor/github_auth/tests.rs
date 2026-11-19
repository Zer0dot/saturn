use super::{resolve_github_access, resolve_github_auth, GithubAccess};
use crate::credentials::CredentialKey;
use crate::db;

async fn test_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::config::DatabaseConfig {
        path: dir.path().join("t.db").to_string_lossy().into_owned(),
        ..Default::default()
    };
    let pool = crate::create_pool(&cfg).await.unwrap();
    crate::run_migrations(&pool).await.unwrap();
    (dir, pool)
}

fn key() -> CredentialKey {
    CredentialKey::from_secret("executor-github-test-secret")
}

/// Canvas runtimes over one user store, each with its own canvas database.
struct Host {
    dir: tempfile::TempDir,
    mints: Mints,
}

/// One canvas runtime's view: its attached pool, config and token cache.
struct Canvas {
    pool: sqlx::SqlitePool,
    cfg: crate::config::GithubConfig,
    cache: crate::github_app::GithubTokenCache,
}

impl Host {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            mints: Mints::default(),
        }
    }

    async fn canvas(&self, id: &str) -> Canvas {
        let database = crate::config::DatabaseConfig {
            path: self
                .dir
                .path()
                .join(format!("{id}.db"))
                .to_string_lossy()
                .into_owned(),
            busy_timeout_secs: 5,
            ..Default::default()
        };
        let store = self.dir.path().join("user.db");
        let pool = db::user_store::open(&database, store.to_str(), id)
            .await
            .unwrap();
        Canvas {
            pool,
            cfg: app_config(id),
            cache: self.mints.cache(),
        }
    }
}

impl Canvas {
    async fn resolve(&self, agent_id: &str) -> Option<crate::github_app::GithubAuth> {
        resolve_github_auth(&self.pool, &key(), &self.cfg, &self.cache, agent_id).await
    }

    async fn agent(&self, title: &str) -> String {
        db::create_agent(&self.pool, title, None, None, None, None, None, None, false)
            .await
            .unwrap()
            .id
    }

    async fn access(&self, agent_id: &str) -> GithubAccess {
        resolve_github_access(&self.pool, &key(), &self.cfg, &self.cache, agent_id).await
    }

    /// The repositories an App token for `agent_id` covers (`None` = all).
    async fn repos(&self, agent_id: &str) -> Option<Vec<String>> {
        match self.access(agent_id).await {
            GithubAccess::Granted(auth) => auth.effective_repos,
            GithubAccess::NoRepositories { .. } => Some(Vec::new()),
            GithubAccess::Unavailable => panic!("no GitHub access for {agent_id}"),
        }
    }
}

fn app_config(canvas_id: &str) -> crate::config::GithubConfig {
    crate::config::GithubConfig {
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
        canvas_id: canvas_id.into(),
        ..Default::default()
    }
}

/// Every installation-token mint, as `(installation_id, repository_ids)`;
/// empty ids is a full-installation token.
#[derive(Clone, Default)]
struct Mints(std::sync::Arc<std::sync::Mutex<Vec<Mint>>>);

type Mint = (i64, Vec<i64>);

impl Mints {
    fn cache(&self) -> crate::github_app::GithubTokenCache {
        self.cache_without(&[])
    }

    /// A cache whose mints GitHub refuses while they name a repository in
    /// `removed` (one no longer in the installation).
    fn cache_without(&self, removed: &[i64]) -> crate::github_app::GithubTokenCache {
        let mints = self.0.clone();
        let removed = removed.to_vec();
        crate::github_app::GithubTokenCache::with_test_minter(move |_, installation, ids, now| {
            mints.lock().unwrap().push((installation, ids.clone()));
            let rejected = ids.iter().any(|id| removed.contains(id));
            async move {
                if rejected {
                    return Err(format!("{}: 422", crate::github_app::SCOPE_REJECTED));
                }
                Ok((format!("ghs-{installation}-{ids:?}"), now + 3600))
            }
        })
    }

    fn taken(&self) -> Vec<Mint> {
        self.0.lock().unwrap().clone()
    }
}

async fn connect_installation(pool: &sqlx::SqlitePool, installation_id: i64) {
    db::save_github_installation(
        pool,
        installation_id,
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

fn repo(id: i64, full_name: &str) -> db::GithubRepo {
    db::GithubRepo {
        id,
        full_name: full_name.into(),
    }
}

#[tokio::test]
async fn active_pat_wins_and_carries_owner_identity() {
    let (_d, pool) = test_pool().await;
    let k = key();
    let enc = crate::credentials::encrypt(&k, "ghp_test_token");
    db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();

    let auth = resolve_github_auth(
        &pool,
        &k,
        &crate::config::GithubConfig::default(),
        &crate::github_app::GithubTokenCache::new(),
        "agent-1",
    )
    .await
    .expect("active PAT must resolve");
    assert_eq!(auth.token, "ghp_test_token");
    assert_eq!(auth.account_login, "octocat");
    assert_eq!(auth.bot_login, "octocat");
    assert_eq!(auth.bot_email, "7+octocat@users.noreply.github.com");
    assert!(auth.pat);
    // A PAT can't be down-scoped: always unrestricted.
    assert_eq!(auth.effective_repos, None);
}

#[tokio::test]
async fn inactive_pat_falls_through_to_app_path() {
    let (_d, pool) = test_pool().await;
    let k = key();
    let enc = crate::credentials::encrypt(&k, "ghp_test_token");
    db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();
    db::set_github_pat_active(&pool, false).await.unwrap();

    // No App provisioned either → no auth at all (NOT the inactive PAT).
    let auth = resolve_github_auth(
        &pool,
        &k,
        &crate::config::GithubConfig::default(),
        &crate::github_app::GithubTokenCache::new(),
        "agent-1",
    )
    .await;
    assert!(auth.is_none());
}

#[tokio::test]
async fn undecryptable_active_pat_degrades_to_no_auth() {
    let (_d, pool) = test_pool().await;
    let other = CredentialKey::from_secret("some-other-instance-key");
    let enc = crate::credentials::encrypt(&other, "ghp_test_token");
    db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();

    // Wrong key: must degrade to None, never fall back to App identity.
    let auth = resolve_github_auth(
        &pool,
        &key(),
        &crate::config::GithubConfig::default(),
        &crate::github_app::GithubTokenCache::new(),
        "agent-1",
    )
    .await;
    assert!(auth.is_none());
}

#[tokio::test]
async fn pat_read_error_never_falls_through_to_app_identity() {
    let server = wiremock::MockServer::start().await;
    // expect(0): reaching the App branch would mint here and fail the test.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path_regex(
            r"^/app/installations/\d+/access_tokens$",
        ))
        .respond_with(wiremock::ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    let (_d, pool) = test_pool().await;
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
    // Break only the PAT read; the App path stays fully resolvable.
    sqlx::query("DROP TABLE github_pat")
        .execute(&pool)
        .await
        .unwrap();

    let cfg = crate::config::GithubConfig {
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
        api_base: server.uri(),
        ..Default::default()
    };
    let auth = resolve_github_auth(
        &pool,
        &key(),
        &cfg,
        &crate::github_app::GithubTokenCache::new(),
        "agent-1",
    )
    .await;
    assert!(auth.is_none(), "PAT read error must fail closed");
}

#[tokio::test]
async fn repo_pool_read_error_never_mints_full_installation_token() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path_regex(
            r"^/app/installations/\d+/access_tokens$",
        ))
        .respond_with(wiremock::ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    let (_d, pool) = test_pool().await;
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
    // An unavailable pool must not be interpreted as an intentionally empty
    // pool, which would request a full-installation token.
    sqlx::query("DROP TABLE github_repo_pool")
        .execute(&pool)
        .await
        .unwrap();
    let cfg = crate::config::GithubConfig {
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
        api_base: server.uri(),
        ..Default::default()
    };
    let auth = resolve_github_auth(
        &pool,
        &key(),
        &cfg,
        &crate::github_app::GithubTokenCache::new(),
        "agent-1",
    )
    .await;
    assert!(auth.is_none(), "repo-pool read error must fail closed");
}

/// The App installation is host-wide but a new canvas must not inherit
/// its repos: with nothing in its own pool it gets no App token. A PAT
/// cannot be scoped and stays available on every canvas.
#[tokio::test]
async fn non_default_canvas_with_an_empty_pool_gets_no_app_token() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path_regex(
            r"^/app/installations/\d+/access_tokens$",
        ))
        .respond_with(wiremock::ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    let cfg = crate::config::GithubConfig {
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(crate::github_app::test_support::TEST_KEY.into()),
        api_base: server.uri(),
        canvas_id: "c-other".into(),
        ..Default::default()
    };
    let k = key();

    // App branch.
    let (_d, pool) = test_pool().await;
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
    let cache = crate::github_app::GithubTokenCache::new();
    assert!(resolve_github_auth(&pool, &k, &cfg, &cache, "agent-1")
        .await
        .is_none());

    // An active PAT is used as on the default canvas.
    let enc = crate::credentials::encrypt(&k, "ghp_test_token");
    db::save_github_pat(&pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();
    let auth = resolve_github_auth(&pool, &k, &cfg, &cache, "agent-1")
        .await
        .expect("PAT is available on every canvas");
    assert!(auth.pat);
    assert_eq!(auth.token, "ghp_test_token");
}

#[tokio::test]
async fn each_canvas_scopes_the_shared_installation_by_its_own_pool() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&default.pool, 42).await;
    db::set_repo_pool(&other.pool, &[repo(10, "acme/base")])
        .await
        .unwrap();

    let auth = default.resolve("agent-1").await.expect("default App token");
    assert_eq!(auth.effective_repos, None);
    let auth = other.resolve("agent-1").await.expect("canvas App token");
    assert_eq!(auth.effective_repos, Some(vec!["acme/base".to_string()]));
    assert_eq!(host.mints.taken(), vec![(42, vec![]), (42, vec![10])]);
    assert!(db::get_repo_pool(&default.pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_pat_saved_on_one_canvas_serves_every_canvas() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&default.pool, 42).await;
    let enc = crate::credentials::encrypt(&key(), "ghp_shared");
    db::save_github_pat(&other.pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();

    for canvas in [&default, &other] {
        let auth = canvas.resolve("agent-1").await.expect("PAT");
        assert!(auth.pat);
        assert_eq!(auth.token, "ghp_shared");
    }
    assert!(host.mints.taken().is_empty());
}

#[tokio::test]
async fn a_new_canvas_gets_only_the_repositories_granted_to_each_agent() {
    let host = Host::new();
    let other = host.canvas("c-other").await;
    connect_installation(&other.pool, 42).await;
    let (asker, bystander) = (other.agent("asker").await, other.agent("bystander").await);
    assert!(matches!(
        other.access(&asker).await,
        GithubAccess::NoRepositories { account_login } if account_login == "acme-org"
    ));

    assert!(
        db::grant_agent_repo(&other.pool, 42, false, &asker, &repo(30, "acme/granted"))
            .await
            .unwrap()
    );
    assert_eq!(other.repos(&asker).await, Some(vec!["acme/granted".into()]));
    assert_eq!(other.repos(&bystander).await, Some(Vec::new()));
    assert_eq!(host.mints.taken(), vec![(42, vec![30])]);
}

#[tokio::test]
async fn every_installed_repository_is_an_explicit_choice_on_a_new_canvas() {
    let host = Host::new();
    let other = host.canvas("c-other").await;
    connect_installation(&other.pool, 42).await;
    assert!(
        db::set_repo_scope(&other.pool, 42, db::RepoPoolMode::All, &[])
            .await
            .unwrap()
    );
    assert_eq!(other.repos("agent-1").await, None);

    assert!(
        db::set_repo_scope(&other.pool, 42, db::RepoPoolMode::None, &[])
            .await
            .unwrap()
    );
    assert_eq!(other.repos("agent-1").await, Some(Vec::new()));
    assert_eq!(host.mints.taken(), vec![(42, vec![])]);
}

/// Each canvas recorded its pool and grants under installation 42; once
/// 43 replaces it, a selection covers none, and so does every other canvas
/// (even one that chose all there).
#[tokio::test]
async fn an_installation_change_resets_every_canvas() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&default.pool, 42).await;
    let selected = db::RepoPoolMode::Selected;
    assert!(
        db::set_repo_scope(&default.pool, 42, selected, &[repo(10, "acme/a")])
            .await
            .unwrap()
    );
    assert!(
        db::set_repo_scope(&other.pool, 42, db::RepoPoolMode::All, &[])
            .await
            .unwrap()
    );
    let agent = other.agent("asker").await;
    assert!(
        db::grant_agent_repo(&other.pool, 42, false, &agent, &repo(30, "acme/c"))
            .await
            .unwrap()
    );
    assert_eq!(default.repos("agent-1").await, Some(vec!["acme/a".into()]));
    assert_eq!(other.repos(&agent).await, None);

    connect_installation(&other.pool, 43).await;
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    assert_eq!(other.repos(&agent).await, Some(Vec::new()));
    assert!(db::get_repo_pool(&default.pool).await.unwrap().is_empty());
    let grants = db::get_agent_repo_extras(&other.pool, &agent).await;
    assert!(grants.unwrap().is_empty());
    assert_eq!(host.mints.taken(), vec![(42, vec![10]), (42, vec![])]);
}

/// A repository that left the installation makes GitHub refuse the scoped
/// mint; the canvas drops it and mints for what is left.
#[tokio::test]
async fn a_repository_gone_from_the_installation_is_dropped_and_the_mint_retried() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(
            "/app/installations/42/access_tokens",
        ))
        .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
            serde_json::json!({ "token": "ghs_list", "expires_at": "2099-01-01T00:00:00Z" }),
        ))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/installation/repositories"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 1,
                "repositories": [{ "id": 10, "full_name": "acme/kept" }],
            })),
        )
        .mount(&server)
        .await;
    let host = Host::new();
    let mut other = host.canvas("c-other").await;
    other.cfg.api_base = server.uri();
    other.cache = host.mints.cache_without(&[20, 30]);
    connect_installation(&other.pool, 42).await;
    let pool = [repo(10, "acme/kept"), repo(20, "acme/gone")];
    assert!(
        db::set_repo_scope(&other.pool, 42, db::RepoPoolMode::Selected, &pool)
            .await
            .unwrap()
    );
    let agent = other.agent("asker").await;
    let gone = repo(30, "acme/gone-too");
    assert!(db::grant_agent_repo(&other.pool, 42, false, &agent, &gone)
        .await
        .unwrap());

    assert_eq!(other.repos(&agent).await, Some(vec!["acme/kept".into()]));
    assert_eq!(
        host.mints.taken(),
        vec![(42, vec![10, 20, 30]), (42, vec![10])]
    );
    let pool = db::get_repo_pool(&other.pool).await.unwrap();
    assert_eq!(pool, vec![repo(10, "acme/kept")]);
    let grants = db::get_agent_repo_extras(&other.pool, &agent).await;
    assert!(grants.unwrap().is_empty());

    // Nothing left: the agent is told it has no repositories.
    assert!(db::set_repo_scope(
        &other.pool,
        42,
        db::RepoPoolMode::Selected,
        &[repo(20, "acme/gone")],
    )
    .await
    .unwrap());
    assert_eq!(other.repos(&agent).await, Some(Vec::new()));
    let scope = db::get_repo_scope(&other.pool, 42, false).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
}

/// Rows written before the pool was recorded per installation are kept as
/// the canvas's selection; with none, the default canvas keeps every repo.
#[tokio::test]
async fn an_unrecorded_pool_is_adopted_under_the_current_installation() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&default.pool, 42).await;
    let scope = db::get_repo_scope(&default.pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::All);

    db::set_repo_pool(&other.pool, &[repo(10, "acme/a")])
        .await
        .unwrap();
    let scope = db::get_repo_scope(&other.pool, 42, false).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::Selected);
    assert_eq!(scope.repos, vec![repo(10, "acme/a")]);
    // Adopted under 42, so 43 drops it.
    connect_installation(&other.pool, 43).await;
    let scope = db::get_repo_scope(&other.pool, 43, false).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert!(db::get_repo_pool(&other.pool).await.unwrap().is_empty());
}

/// A writer that read installation 42 before 43 replaced it changes
/// nothing: 43's pool, grants and record stay as they are, and the default
/// canvas is not reopened to every repository of 42.
#[tokio::test]
async fn a_write_for_a_replaced_installation_changes_nothing() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&other.pool, 42).await;
    connect_installation(&other.pool, 43).await;
    let selected = db::RepoPoolMode::Selected;
    assert!(
        db::set_repo_scope(&other.pool, 43, selected, &[repo(10, "acme/a")])
            .await
            .unwrap()
    );
    let agent = other.agent("asker").await;
    assert!(
        db::grant_agent_repo(&other.pool, 43, false, &agent, &repo(30, "acme/c"))
            .await
            .unwrap()
    );
    let stamp = || async {
        db::get_setting(&other.pool, db::REPO_SCOPE_KEY)
            .await
            .unwrap()
    };
    let before = stamp().await;

    let all = db::RepoPoolMode::All;
    assert!(!db::set_repo_scope(&other.pool, 42, all, &[]).await.unwrap());
    let pruned = db::prune_repo_scope(&other.pool, 42, false, &[]).await;
    assert!(pruned.unwrap().is_none());
    let granted = db::grant_agent_repo(&other.pool, 42, false, &agent, &repo(40, "x/y")).await;
    assert!(!granted.unwrap());
    let scope = db::get_repo_scope(&other.pool, 42, false).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);

    assert_eq!(stamp().await, before);
    assert_eq!(
        db::get_repo_pool(&other.pool).await.unwrap(),
        vec![repo(10, "acme/a")]
    );
    let grants = db::get_agent_repo_extras(&other.pool, &agent)
        .await
        .unwrap();
    assert_eq!(grants, vec![repo(30, "acme/c")]);
    // On the default canvas a stale read must not record (and so open)
    // every repository of the replaced installation.
    let scope = db::get_repo_scope(&default.pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert!(db::get_setting(&default.pool, db::REPO_SCOPE_KEY)
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        other.repos(&agent).await,
        Some(vec!["acme/a".into(), "acme/c".into()])
    );
}

/// An unreadable pool record never widens a canvas's scope: its rows stay
/// the selection, and with none even the default canvas covers nothing.
#[tokio::test]
async fn an_unreadable_pool_record_never_opens_every_repository() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let other = host.canvas("c-other").await;
    connect_installation(&default.pool, 42).await;
    for canvas in [&default, &other] {
        db::set_setting(&canvas.pool, db::REPO_SCOPE_KEY, "{unreadable")
            .await
            .unwrap();
    }
    db::set_repo_pool(&other.pool, &[repo(10, "acme/a")])
        .await
        .unwrap();

    let scope = db::get_repo_scope(&default.pool, 42, true).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::None);
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    let scope = db::get_repo_scope(&other.pool, 42, false).await.unwrap();
    assert_eq!(scope.mode, db::RepoPoolMode::Selected);
    assert_eq!(scope.repos, vec![repo(10, "acme/a")]);
    assert_eq!(other.repos("agent-1").await, Some(vec!["acme/a".into()]));
    assert_eq!(host.mints.taken(), vec![(42, vec![10])]);
}

/// A selection never widens to every repository. On the default canvas,
/// where a fresh pool is `all`, a selected pool left with no repositories
/// is `none` however it got there: stored empty, pruned by a listing,
/// pruned after GitHub refused a mint, or recorded under a replaced
/// installation.
#[tokio::test]
async fn a_selection_left_empty_is_none_even_on_the_default_canvas() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(
            "/app/installations/42/access_tokens",
        ))
        .respond_with(wiremock::ResponseTemplate::new(201).set_body_json(
            serde_json::json!({ "token": "ghs_list", "expires_at": "2099-01-01T00:00:00Z" }),
        ))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/installation/repositories"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 1,
                "repositories": [{ "id": 10, "full_name": "acme/kept" }],
            })),
        )
        .mount(&server)
        .await;
    let host = Host::new();
    let mut default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    default.cfg.api_base = server.uri();
    default.cache = host.mints.cache_without(&[20]);
    connect_installation(&default.pool, 42).await;
    let selected = db::RepoPoolMode::Selected;
    let none = (db::RepoPoolMode::None, Vec::new());
    let store = &default.pool;
    let scope = |installation_id| async move {
        let scope = db::get_repo_scope(store, installation_id, true)
            .await
            .unwrap();
        (scope.mode, scope.repos)
    };
    let gone = [repo(20, "acme/gone")];

    // Stored: a selection of nothing.
    assert!(db::set_repo_scope(&default.pool, 42, selected, &[])
        .await
        .unwrap());
    assert_eq!(scope(42).await, none);

    // Listed: every selected repository left the installation.
    assert!(db::set_repo_scope(&default.pool, 42, selected, &gone)
        .await
        .unwrap());
    let pruned = db::prune_repo_scope(&default.pool, 42, true, &[10]).await;
    let pruned = pruned.unwrap().unwrap();
    assert_eq!((pruned.mode, pruned.repos), none);
    assert_eq!(scope(42).await, none);

    // Refused mint: the self-heal prune finds nothing left.
    assert!(db::set_repo_scope(&default.pool, 42, selected, &gone)
        .await
        .unwrap());
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    assert_eq!(scope(42).await, none);

    // Replaced installation: the selection made under 42 doesn't carry over,
    // and neither does none; all, the connector's explicit choice, does.
    let kept = [repo(10, "acme/kept")];
    assert!(db::set_repo_scope(&default.pool, 42, selected, &kept)
        .await
        .unwrap());
    connect_installation(&default.pool, 43).await;
    assert_eq!(scope(43).await, none);
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    let (no_repos, all) = (db::RepoPoolMode::None, db::RepoPoolMode::All);
    assert!(db::set_repo_scope(&default.pool, 43, no_repos, &[])
        .await
        .unwrap());
    connect_installation(&default.pool, 44).await;
    assert_eq!(scope(44).await, none);
    assert!(db::set_repo_scope(&default.pool, 44, all, &[])
        .await
        .unwrap());
    connect_installation(&default.pool, 45).await;
    assert_eq!(scope(45).await, (all, Vec::new()));

    // Switching or disconnecting clears the installation first; the clear
    // keeps the choice, narrowed, so reconnecting can't reopen a selection.
    assert!(db::set_repo_scope(&default.pool, 45, selected, &kept)
        .await
        .unwrap());
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 45).await;
    assert_eq!(scope(45).await, none);
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 46).await;
    assert_eq!(scope(46).await, none);
    assert!(db::set_repo_scope(&default.pool, 46, all, &[])
        .await
        .unwrap());
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 47).await;
    assert_eq!(scope(47).await, (all, Vec::new()));
    assert_eq!(host.mints.taken(), vec![(42, vec![20])]);
}

/// Clearing with no installation connected keeps an unreadable record or
/// unrecorded repositories as a narrowed choice, so the next connection
/// doesn't read as a first one and open the default canvas to `all`. Only
/// a canvas that recorded nothing starts over.
#[tokio::test]
async fn a_clear_with_nothing_connected_never_reopens_the_default_canvas() {
    let host = Host::new();
    let default = host.canvas(db::DEFAULT_CANVAS_ID).await;
    let mode = |installation_id| {
        let store = default.pool.clone();
        async move {
            db::get_repo_scope(&store, installation_id, true)
                .await
                .unwrap()
                .mode
        }
    };

    // Unreadable record, no installation (picking one clears first).
    db::set_setting(&default.pool, db::REPO_SCOPE_KEY, "{unreadable")
        .await
        .unwrap();
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 42).await;
    assert_eq!(mode(42).await, db::RepoPoolMode::None);
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));

    // Repositories with no recorded mode, no installation.
    db::clear_github_installation(&default.pool).await.unwrap();
    sqlx::query("DELETE FROM settings WHERE key = ?")
        .bind(db::REPO_SCOPE_KEY)
        .execute(&default.pool)
        .await
        .unwrap();
    db::set_repo_pool(&default.pool, &[repo(10, "acme/a")])
        .await
        .unwrap();
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 43).await;
    assert_eq!(mode(43).await, db::RepoPoolMode::None);

    // Nothing recorded at all: a first connection, `all` as on main.
    db::clear_github_installation(&default.pool).await.unwrap();
    sqlx::query("DELETE FROM settings WHERE key = ?")
        .bind(db::REPO_SCOPE_KEY)
        .execute(&default.pool)
        .await
        .unwrap();
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 44).await;
    assert_eq!(mode(44).await, db::RepoPoolMode::All);
    assert!(host.mints.taken().is_empty());
}

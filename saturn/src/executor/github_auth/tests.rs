use super::{resolve_github_access, resolve_github_auth, GithubAccess};
use crate::config::GithubConfig;
use crate::credentials::CredentialKey;
use crate::db;
use crate::github_app::{GithubAuth, GithubTokenCache};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
    cfg: GithubConfig,
    cache: GithubTokenCache,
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
    async fn resolve(&self, agent_id: &str) -> Option<GithubAuth> {
        resolve_github_auth(&self.pool, &key(), &self.cfg, &self.cache, agent_id).await
    }

    async fn agent(&self, title: &str) -> String {
        db::create_agent(&self.pool, db::NewAgent::new(title))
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
            GithubAccess::Unavailable | GithubAccess::Unknown => {
                panic!("no GitHub access for {agent_id}")
            }
        }
    }
}

fn app_config(canvas_id: &str) -> GithubConfig {
    GithubConfig {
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
    fn cache(&self) -> GithubTokenCache {
        self.cache_without(&[])
    }

    /// A cache whose mints GitHub refuses while they name a repository in
    /// `removed` (one no longer in the installation).
    fn cache_without(&self, removed: &[i64]) -> GithubTokenCache {
        let mints = self.0.clone();
        let removed = removed.to_vec();
        GithubTokenCache::with_test_minter(move |_, installation, ids, now| {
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

/// Records `mode` over `repos` as the canvas's choice under `installation_id`.
async fn choose(
    pool: &sqlx::SqlitePool,
    installation_id: i64,
    mode: db::RepoPoolMode,
    repos: &[db::GithubRepo],
) {
    let saved = db::set_repo_scope(pool, installation_id, mode, repos).await;
    assert!(saved.unwrap(), "choice under {installation_id} must save");
}

/// Resolution with no App configured: the PAT or nothing.
async fn resolve_without_app(pool: &sqlx::SqlitePool, key: &CredentialKey) -> Option<GithubAuth> {
    let (cfg, cache) = (GithubConfig::default(), GithubTokenCache::new());
    resolve_github_auth(pool, key, &cfg, &cache, "agent-1").await
}

/// Resolution through an App whose API is `server`, on canvas `canvas_id`.
async fn resolve_with_app(
    pool: &sqlx::SqlitePool,
    server: &MockServer,
    canvas_id: &str,
) -> Option<GithubAuth> {
    let cfg = GithubConfig {
        api_base: server.uri(),
        ..app_config(canvas_id)
    };
    resolve_github_auth(pool, &key(), &cfg, &GithubTokenCache::new(), "agent-1").await
}

/// An App API whose token endpoint must never be called.
async fn no_mint_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(r"^/app/installations/\d+/access_tokens$"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    server
}

/// An App API that mints for installation 42 and lists only `acme/kept`.
async fn listing_server() -> MockServer {
    let server = MockServer::start().await;
    let token = serde_json::json!({ "token": "ghs_list", "expires_at": "2099-01-01T00:00:00Z" });
    Mock::given(method("POST"))
        .and(path("/app/installations/42/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(token))
        .mount(&server)
        .await;
    let listing = serde_json::json!({
        "total_count": 1,
        "repositories": [{ "id": 10, "full_name": "acme/kept" }],
    });
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(listing))
        .mount(&server)
        .await;
    server
}

async fn save_pat(pool: &sqlx::SqlitePool, key: &CredentialKey, token: &str) {
    let enc = crate::credentials::encrypt(key, token);
    db::save_github_pat(pool, &enc, "octocat", Some(7), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn active_pat_wins_and_carries_owner_identity() {
    let pool = crate::test_support::pool().await;
    save_pat(&pool, &key(), "ghp_test_token").await;
    let auth = resolve_without_app(&pool, &key())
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

/// With the App connected, an inactive PAT leaves the turn to it, while an
/// undecryptable one never swaps identity.
#[tokio::test]
async fn inactive_pats_defer_to_the_app_and_undecryptable_ones_fail_closed() {
    let host = Host::new();
    let canvas = host.canvas(db::DEFAULT_CANVAS_ID).await;
    save_pat(&canvas.pool, &key(), "ghp_test_token").await;
    db::set_github_pat_active(&canvas.pool, false)
        .await
        .unwrap();
    let no_app = resolve_without_app(&canvas.pool, &key()).await;
    assert!(no_app.is_none(), "an inactive PAT never authenticates");

    connect_installation(&canvas.pool, 42).await;
    let auth = canvas.resolve("agent-1").await.expect("App identity");
    assert!(!auth.pat);
    assert_eq!(host.mints.taken(), vec![(42, vec![])]);

    let other = CredentialKey::from_secret("some-other-instance-key");
    save_pat(&canvas.pool, &other, "ghp_test_token").await;
    let unreadable = canvas.resolve("agent-1").await;
    assert!(unreadable.is_none(), "wrong key: never the App identity");
    let server = no_mint_server().await;
    let unreadable = resolve_with_app(&canvas.pool, &server, db::DEFAULT_CANVAS_ID).await;
    assert!(unreadable.is_none(), "wrong key: no mint is attempted");
}

/// Breaking one read leaves the App path fully resolvable; an unavailable
/// pool must not read as an empty one, which mints for the installation.
#[tokio::test]
async fn pat_or_repo_pool_read_errors_never_reach_the_app_identity() {
    for table in ["github_pat", "github_repo_pool"] {
        let server = no_mint_server().await;
        let pool = crate::test_support::pool().await;
        connect_installation(&pool, 42).await;
        sqlx::query(&format!("DROP TABLE {table}"))
            .execute(&pool)
            .await
            .unwrap();
        let auth = resolve_with_app(&pool, &server, db::DEFAULT_CANVAS_ID).await;
        assert!(auth.is_none(), "{table} read error must fail closed");
    }
}

#[tokio::test]
async fn a_failed_read_or_mint_says_nothing_about_the_access() {
    let missing = ["github_pat", "github_installation", "github_repo_pool"];
    for broken in missing.into_iter().chain(["github_agent_repo", "mint", ""]) {
        let pool = crate::test_support::pool().await;
        let agent = crate::test_support::agent(&pool, "a").await.id;
        connect_installation(&pool, 42).await;
        choose(
            &pool,
            42,
            db::RepoPoolMode::Selected,
            &[repo(8, "acme/api")],
        )
        .await;
        db::add_agent_repo_extra(&pool, &agent, &repo(7, "acme/site"))
            .await
            .unwrap();
        let refused = if broken == "mint" {
            vec![7]
        } else {
            Vec::new()
        };
        let cache = Mints::default().cache_without(&refused);
        if broken.starts_with("github") {
            sqlx::query(&format!("DROP TABLE {broken}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        // No server listens here: the installation cannot be listed either.
        let cfg = GithubConfig {
            api_base: "http://127.0.0.1:9".into(),
            ..app_config(db::DEFAULT_CANVAS_ID)
        };
        let access = resolve_github_access(&pool, &key(), &cfg, &cache, &agent).await;
        let repos = access.fact().map(|fact| fact["repos"].clone());
        let expected = broken
            .is_empty()
            .then(|| serde_json::json!(["acme/site", "acme/api"]));
        assert_eq!(repos, expected, "{broken}");
    }
}

/// The App installation is host-wide but a new canvas must not inherit
/// its repos: with nothing in its own pool it gets no App token. A PAT
/// cannot be scoped and stays available on every canvas.
#[tokio::test]
async fn non_default_canvas_with_an_empty_pool_gets_no_app_token() {
    let server = no_mint_server().await;
    let pool = crate::test_support::pool().await;
    connect_installation(&pool, 42).await;
    assert!(resolve_with_app(&pool, &server, "c-other").await.is_none());

    save_pat(&pool, &key(), "ghp_test_token").await;
    let auth = resolve_with_app(&pool, &server, "c-other")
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
    save_pat(&other.pool, &key(), "ghp_shared").await;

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
    choose(&other.pool, 42, db::RepoPoolMode::All, &[]).await;
    assert_eq!(other.repos("agent-1").await, None);

    choose(&other.pool, 42, db::RepoPoolMode::None, &[]).await;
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
    choose(&default.pool, 42, selected, &[repo(10, "acme/a")]).await;
    choose(&other.pool, 42, db::RepoPoolMode::All, &[]).await;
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
    let server = listing_server().await;
    let host = Host::new();
    let mut other = host.canvas("c-other").await;
    other.cfg.api_base = server.uri();
    other.cache = host.mints.cache_without(&[20, 30]);
    connect_installation(&other.pool, 42).await;
    let pool = [repo(10, "acme/kept"), repo(20, "acme/gone")];
    choose(&other.pool, 42, db::RepoPoolMode::Selected, &pool).await;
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
    choose(
        &other.pool,
        42,
        db::RepoPoolMode::Selected,
        &[repo(20, "acme/gone")],
    )
    .await;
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
    choose(&other.pool, 43, selected, &[repo(10, "acme/a")]).await;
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
    let server = listing_server().await;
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
    choose(&default.pool, 42, selected, &[]).await;
    assert_eq!(scope(42).await, none);

    // Listed: every selected repository left the installation.
    choose(&default.pool, 42, selected, &gone).await;
    let pruned = db::prune_repo_scope(&default.pool, 42, true, &[10]).await;
    let pruned = pruned.unwrap().unwrap();
    assert_eq!((pruned.mode, pruned.repos), none);
    assert_eq!(scope(42).await, none);

    // Refused mint: the self-heal prune finds nothing left.
    choose(&default.pool, 42, selected, &gone).await;
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    assert_eq!(scope(42).await, none);

    // Replaced installation: the selection made under 42 doesn't carry over,
    // and neither does none; all, the connector's explicit choice, does.
    let kept = [repo(10, "acme/kept")];
    choose(&default.pool, 42, selected, &kept).await;
    connect_installation(&default.pool, 43).await;
    assert_eq!(scope(43).await, none);
    assert_eq!(default.repos("agent-1").await, Some(Vec::new()));
    let (no_repos, all) = (db::RepoPoolMode::None, db::RepoPoolMode::All);
    choose(&default.pool, 43, no_repos, &[]).await;
    connect_installation(&default.pool, 44).await;
    assert_eq!(scope(44).await, none);
    choose(&default.pool, 44, all, &[]).await;
    connect_installation(&default.pool, 45).await;
    assert_eq!(scope(45).await, (all, Vec::new()));

    // Switching or disconnecting clears the installation first; the clear
    // keeps the choice, narrowed, so reconnecting can't reopen a selection.
    choose(&default.pool, 45, selected, &kept).await;
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 45).await;
    assert_eq!(scope(45).await, none);
    db::clear_github_installation(&default.pool).await.unwrap();
    connect_installation(&default.pool, 46).await;
    assert_eq!(scope(46).await, none);
    choose(&default.pool, 46, all, &[]).await;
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

    // Nothing recorded at all: a first connection, `all`.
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

/// What a prompt says of the parent's access never becomes a credential.
#[tokio::test]
async fn no_fork_or_copy_mints_for_the_grants_of_its_parent() {
    use crate::skills::run::{spawn_skill_fork, SkillForkParams};
    use crate::skills::scout::{spawn_scout_fork, Review};
    use crate::trigger_fork::{spawn_trigger_fork, TriggerForkContext};

    let pool = crate::test_support::pool().await;
    let parent = crate::test_support::agent(&pool, "parent").await;
    connect_installation(&pool, 42).await;
    let shared = [repo(8, "acme/api")];
    choose(&pool, 42, db::RepoPoolMode::Selected, &shared).await;
    db::add_agent_repo_extra(&pool, &parent.id, &repo(7, "acme/site"))
        .await
        .unwrap();
    let config = crate::Config {
        github: app_config(db::DEFAULT_CANVAS_ID),
        ..Default::default()
    };
    let mut executor = crate::executor::ExecutorContext::for_tests(pool.clone(), config);
    let (events, map) = (executor.events.clone(), executor.interrupt_map.clone());
    let workspace = crate::config::WorkspaceConfig {
        enabled: false,
        ..Default::default()
    };

    let mut heirs = Vec::new();
    for kind in ["schedule", "watcher", "webhook"] {
        let trigger = db::create_integration(
            &pool, kind, kind, kind, "{}", true, "shared", "user", "system",
        );
        let ctx = TriggerForkContext {
            pool: &pool,
            events: &events,
            interrupt_map: &map,
            workspace: &workspace,
        };
        let trigger = trigger.await.unwrap();
        let fork = spawn_trigger_fork(ctx, &trigger, "due", "due", &parent).await;
        heirs.push((kind, fork.unwrap()));
    }
    for (kind, review) in [
        ("skill scout", Review::Skill),
        ("tool scout", Review::Tool { pins: Vec::new() }),
    ] {
        let scout = spawn_scout_fork(review, &pool, &events, &map, &workspace, &parent, 60);
        heirs.push((kind, scout.await.unwrap()));
    }
    let skill = SkillForkParams {
        skill_name: "notes",
        rendered_body: "Write notes.",
        allowed_tools: &[],
        asker: db::MessageSender::Agent(parent.id.clone()),
        caller_label: parent.id.clone(),
        parent_agent_id: &parent.id,
        snapshot: None,
        model: None,
        model_tier: None,
        workstream: None,
        callback_ping_interval: 60,
        skills_dir: "/nonexistent",
        workspace_root: None,
        bash_user: None,
    };
    let Ok((skill, _)) = spawn_skill_fork(&pool, &events, skill).await else {
        panic!("no skill fork")
    };
    heirs.push(("skill", skill.id));
    let asker = db::MessageSender::User("u".into());
    let ask = db::create_initial_ask(&pool, &parent, &asker, "why?", &[], 60, None);
    let ask = ask.await.unwrap().fork;
    let skills = Default::default();
    let promoted = db::materialize_persistent_fork(&pool, &skills, &ask, "promoted");
    heirs.push(("promoted", promoted.await.unwrap().id));
    heirs.push(("ask", ask.id));
    let copy =
        db::duplicate_persistent_agent(&pool, &Default::default(), &parent, "copy", None).await;
    heirs.push(("duplicate", copy.unwrap().id));

    let mut minted = async |id: &str| {
        let mints = Mints::default();
        executor.github_token_cache = mints.cache();
        let agent = db::get_agent(&pool, id).await.unwrap().unwrap();
        let access = executor.resolve_github_access(&agent).await;
        assert!(access.auth().is_some(), "{id}");
        mints.taken()
    };
    assert_eq!(minted(&parent.id).await, [(42, vec![7, 8])]);
    for (kind, id) in &heirs {
        assert_eq!(minted(id).await, [(42, vec![8])], "{kind}");
    }
    let (_, fork) = &heirs[0];
    db::add_agent_repo_extra(&pool, fork, &repo(9, "acme/docs"))
        .await
        .unwrap();
    assert_eq!(minted(fork).await, [(42, vec![8, 9])], "its own grant");
}

#[tokio::test]
async fn a_skill_run_has_no_grant_of_its_host_with_or_without_its_history() {
    use crate::skills::run::{spawn_skill_fork, SkillForkParams};

    let pool = crate::test_support::pool().await;
    let host = crate::test_support::agent(&pool, "host").await;
    connect_installation(&pool, 42).await;
    choose(
        &pool,
        42,
        db::RepoPoolMode::Selected,
        &[repo(8, "acme/api")],
    )
    .await;
    db::add_agent_repo_extra(&pool, &host.id, &repo(7, "acme/site"))
        .await
        .unwrap();
    let config = crate::Config {
        github: app_config(db::DEFAULT_CANVAS_ID),
        ..Default::default()
    };
    let mut executor = crate::executor::ExecutorContext::for_tests(pool.clone(), config);
    let events = executor.events.clone();
    for snapshot in [None, Some(1)] {
        let params = SkillForkParams {
            skill_name: "notes",
            rendered_body: "Write notes.",
            allowed_tools: &[],
            asker: db::MessageSender::Agent(host.id.clone()),
            caller_label: host.id.clone(),
            parent_agent_id: &host.id,
            snapshot,
            model: None,
            model_tier: None,
            workstream: None,
            callback_ping_interval: 60,
            skills_dir: "/nonexistent",
            workspace_root: None,
            bash_user: None,
        };
        let Ok((run, _)) = spawn_skill_fork(&pool, &events, params).await else {
            panic!("no skill fork")
        };
        let mints = Mints::default();
        executor.github_token_cache = mints.cache();
        let access = executor.resolve_github_access(&run).await;
        assert!(access.auth().is_some(), "{snapshot:?}");
        assert_eq!(mints.taken(), [(42, vec![8])], "{snapshot:?}");
    }
}

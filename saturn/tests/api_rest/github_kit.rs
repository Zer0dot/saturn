//! GitHub fixtures shared by the `github_*` suites: a mock GitHub, an app
//! wired to it with alice logged in, and seeds for the App and installation.

use super::support::user_id;
use crate::common::*;
use axum::Router;
use saturn::config::{Config, GithubConfig};
use saturn::db::{self, GithubRepo};
use saturn::events::SystemEvent;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// Throwaway 2048-bit RSA key, generated solely for these tests.
pub(crate) const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDAN+c2EN/RD7Vg\n\
JTY3bmzDbqPewwYAtQ2WrGIGN3Ie4iucoDaP8U27nrl1xLYyOIcx6DjTMnna0O4R\n\
VZ5eS7dFRHG+z0NPJnLV39XgoiFvbSuUaUOagic7JD4DkGPGFA4Oz9XFyCEDpZlp\n\
ntQJ8KgbPQk0nFZN4r4+oMNnqXbPvjZM7NqTT5h00rAb86/XJJ1NjtRTtZoATd83\n\
4zBGyUsjhcGeaERYywUKvFLb8iEiASTME0f1GYuOiWgQ/xqsqSvVsLnGTHjlifnT\n\
1Myeq0TsK8wm/i3PwMQEuxW5RFJYuQUv6JFXWkyZoYO4rJLH7gSzTt312YGcTxwe\n\
mgSNGsoFAgMBAAECggEALOLhEzcNjPxmFnWaG4elzl1f1v0jwbaF3dGTcnAwLhYS\n\
qRigpSxsQovmMyIkicW5jGX2HxuCaR6w+UtNGCgGPB6nkS9FQI5x8o+6miJCPIr5\n\
ykZqiwIptx3XfW2SXwb/4WWXPgBl9TwOfyOf0FJqbzHpnGeFn9p7IpTYDLT+EbSp\n\
xl65rI6R9VIk7EKV8UEINRQfNOcLUJDWcbtfg9dEhPq7C+LJkTnbhn/npfpLwt7e\n\
VPI19Z4b4/lBi1u5kkNJh2ttuhSloVJ/rwEblCFZhWsB2cCikFIPGy0Ag7XJcRkL\n\
THlvsLzBSBuEVh6pNSxt9ZyhAKiUZLT3RScJ1fQ1YQKBgQDjmQpBd38FeA8ar6qr\n\
36+yd9mAPLljITrSDyqkVq3hVODOkBzqbSmGgf12KZwCySr2GKLqDwA4jJv9bk7t\n\
h0DtXWw0ZKEolLDk0I6R5ouhPFZHxzQ7wwATrS8wuCJdmsBtSgDltv0TfUpTK/y5\n\
MxhjU9PQ5Sfvau5EINcGIXiEPwKBgQDYNJzgYWXPRpCPbX9xosPY7zIcq7CaChhr\n\
ukm4x/soB6orBCkAdfHXYq7Vo7elJwLbzUHh2XOg200BpHk6KRKrOJ6hZE5QFQcZ\n\
iZ4bUUQ2PeBebFOTSdTnykvdxCN5x25IUOH68jA5ss8nJ5oMXorn3NPudyyaIjvX\n\
sCx2PaHQuwKBgQCvJsCIvzBmgg2FqPi8SmmI+8jLcm/tBM6ih392dypbRZm3/Znz\n\
Is0ZMYJgZAcm8a95Ml51p9OwsSz+rNxa2YKy6PlznJmVhFBZ1tJRH84G6Esx8/CT\n\
qS6u9dFiOeJgjM5XjOMB5X//dqUzOp/D2rmC/yj8Es5X5r+0eF1h33JCuwKBgD7w\n\
IfLXp5GNUyvNjloALc8K4qWh/Uj6Q12o3ykhXiWrBYh8L4toyjwPCCI9BIrZLmXZ\n\
/KHIcXaUIHin7npV1o9tbhBBaOK7HFP80b/WCmtX2+bg1ft8dLP9GdS28jTTL3Fx\n\
yjcJJazGNrOJPbj4FKumhzNWEe/Uo2MIcAkDrAVdAoGBANtkjivp8Qq2hlxYumo0\n\
1LgNWdTnc7eROgAJlen/PJGCBHQWJw0GM6AOVMlSP6UN/V9fI7uA1d0zD0PIYXOG\n\
cnkYwYoKT1EJ2jDdBuNm2ZVl7gVYkf1Da4ayo/9U4XGDAmrlrtIZhZxe0QbINosE\n\
X008IIZD51/mmlfr6+6FKQeB\n\
-----END PRIVATE KEY-----";

/// A config-provisioned App whose install host and API are both `api`.
pub(crate) fn app_config(api: &str) -> GithubConfig {
    GithubConfig {
        canvas_id: "default".into(),
        app_id: Some("123456".into()),
        app_slug: Some("saturn-app".into()),
        private_key: Some(TEST_KEY.into()),
        callback_url: Some("http://localhost:3000/api/v1/auth/github/callback".into()),
        post_auth_redirect: Some("http://localhost:5173/".into()),
        github_base: api.to_string(),
        api_base: api.to_string(),
    }
}

/// Callback URLs but no App credentials: the manifest `/app/new` flow is open.
pub(crate) fn url_only(api: &str) -> GithubConfig {
    GithubConfig {
        canvas_id: "default".into(),
        app_id: None,
        app_slug: None,
        private_key: None,
        callback_url: Some("https://saturn.test/api/v1/auth/github/callback".into()),
        post_auth_redirect: Some("https://saturn.test/".into()),
        github_base: "https://github.test".into(),
        api_base: api.into(),
    }
}

/// [`url_only`] with an API that never answers.
pub(crate) fn url_only_offline(_: &str) -> GithubConfig {
    url_only("https://api.github.test")
}

/// No App at all; only the API base, so PAT mode is the sole auth.
pub(crate) fn pat_only(api: &str) -> GithubConfig {
    GithubConfig {
        api_base: api.to_string(),
        ..Default::default()
    }
}

pub(crate) fn unconfigured(_: &str) -> GithubConfig {
    GithubConfig::default()
}

/// A mock GitHub, an app configured against it and alice logged in.
pub(crate) struct Gh {
    pub mock: MockServer,
    pub app: Router,
    pub pool: SqlitePool,
    pub events: broadcast::Sender<SystemEvent>,
    pub alice: Api,
    pub alice_id: String,
}

impl Gh {
    /// `github` builds the GitHub config from the mock's URI.
    pub async fn new(github: impl FnOnce(&str) -> GithubConfig) -> Self {
        let mock = MockServer::start().await;
        let config = Config {
            github: github(&mock.uri()),
            ..Default::default()
        };
        let (app, pool, events) = test_app_with_config_and_events(config).await;
        let alice = Api::login(&app, "alice").await;
        let alice_id = user_id(&pool, "alice").await;
        Self {
            mock,
            app,
            pool,
            events,
            alice,
            alice_id,
        }
    }

    pub async fn status(&self, refresh: bool) -> Value {
        let query = if refresh { "?refresh=1" } else { "" };
        let uri = format!("/api/v1/auth/github/status{query}");
        self.alice.get(&uri).await.ok()
    }

    /// Runs `GET /start` as `who`; returns the state cookie and the state param.
    pub async fn begin_install(&self, who: &Api) -> (String, String) {
        let start = who.get("/api/v1/auth/github/start").await;
        let state = state_param(start.header("location")).expect("state param in URL");
        (state_cookie(&start).expect("state cookie set"), state)
    }

    pub async fn installation(&self) -> Option<db::GithubInstallation> {
        db::get_github_installation(&self.pool).await.unwrap()
    }
}

/// `who` plus extra cookies, e.g. a state cookie.
pub(crate) fn with_cookie(who: &Api, extra: &str) -> Api {
    Api::new(&who.app, &format!("{}; {extra}", who.cookie))
}

pub(crate) async fn pool_ids(pool: &SqlitePool) -> Vec<i64> {
    let pool = db::get_repo_pool(pool).await.unwrap();
    pool.into_iter().map(|repo| repo.id).collect()
}

pub(crate) async fn extra_ids(pool: &SqlitePool, agent_id: &str) -> Vec<i64> {
    let extras = db::get_agent_repo_extras(pool, agent_id).await.unwrap();
    extras.into_iter().map(|repo| repo.id).collect()
}

pub(crate) fn repo(id: i64, full_name: &str) -> GithubRepo {
    GithubRepo {
        id,
        full_name: full_name.into(),
    }
}

pub(crate) async fn mount(mock: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
    Mock::given(method(verb))
        .and(path(at))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(mock)
        .await;
}

/// The installation metadata and `{slug}[bot]` lookups the install callback makes.
pub(crate) async fn mount_installation_mocks(mock: &MockServer, installation_id: i64) {
    let installation = json!({
        "account": { "login": "acme-org", "type": "Organization" },
        "app_slug": "saturn-app",
        "repository_selection": "selected",
    });
    let at = format!("/app/installations/{installation_id}");
    mount(mock, "GET", &at, 200, installation).await;
    let bot = json!({ "id": 99887766 });
    mount(mock, "GET", "/users/saturn-app[bot]", 200, bot).await;
}

/// A token mint for `installation_id` plus its repository list.
pub(crate) async fn mount_repos(mock: &MockServer, installation_id: i64, repos: &[(i64, &str)]) {
    let token = json!({ "token": "ghs_list", "expires_at": "2099-01-01T00:00:00Z" });
    let at = format!("/app/installations/{installation_id}/access_tokens");
    mount(mock, "POST", &at, 201, token).await;
    let repositories: Vec<_> = repos
        .iter()
        .map(|(id, name)| json!({ "id": id, "full_name": name }))
        .collect();
    let list = json!({ "total_count": repos.len(), "repositories": repositories });
    mount(mock, "GET", "/installation/repositories", 200, list).await;
}

/// The `name=value` head of the state Set-Cookie, ready to replay.
pub(crate) fn state_cookie(reply: &Reply) -> Option<String> {
    reply.headers.get_all("set-cookie").iter().find_map(|h| {
        let head = h.to_str().ok()?.split(';').next()?;
        head.starts_with("saturn_github_oauth_state=")
            .then(|| head.to_string())
    })
}

pub(crate) fn state_param(url: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("state="))
        .map(str::to_string)
}

/// A redirect back to the visualizer with `github_auth=<status>` and, if
/// given, the `key=value` query pair `param`.
#[track_caller]
pub(crate) fn assert_callback_redirect(
    label: &str,
    reply: &Reply,
    status: &str,
    param: Option<&str>,
) {
    let redirected = reply.status.is_redirection();
    assert!(redirected, "{label}: {}: {}", reply.status, reply.text);
    let loc = reply.header("location");
    let wanted = format!("github_auth={status}");
    assert!(loc.contains(&wanted), "{label}: {loc}");
    if let Some(param) = param {
        assert!(loc.contains(param), "{label}: {loc}");
    }
}

/// `saturn-app` installed on `acme-org`.
pub(crate) async fn seed_installation(
    pool: &SqlitePool,
    installation_id: i64,
    selection: &str,
    by: Option<&str>,
) {
    db::save_github_installation(
        pool,
        installation_id,
        "acme-org",
        Some("Organization"),
        "saturn-app",
        "saturn-app[bot]",
        Some(99887766),
        Some(selection),
        by,
    )
    .await
    .unwrap();
}

/// A manifest-provisioned `saturn-app` row holding `key` as its stored key.
pub(crate) async fn seed_app(
    pool: &SqlitePool,
    app_id: i64,
    key: &[u8],
    owner: Option<&str>,
    by: Option<&str>,
) {
    db::save_github_app(
        pool,
        app_id,
        "saturn-app",
        None,
        key,
        None,
        None,
        Some("manifest"),
        owner,
        by,
    )
    .await
    .unwrap();
}

/// [`TEST_KEY`] encrypted under the test credential key.
pub(crate) fn readable_key() -> Vec<u8> {
    saturn::credentials::encrypt(&test_credential_key(), TEST_KEY)
}

//! Who may change the GitHub setup. Every handler that changes it names its
//! [`GithubAction`] and asks [`authorize_github`]; the capabilities the
//! status and repository listings report come from the same rule.
//! Later policies (per-user GitHub links, org roles) are added here only.

use crate::api::{ApiError, AppState};
use crate::db;
use axum::http::StatusCode;
use serde::Serialize;

/// A change to the GitHub setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum GithubAction {
    /// Set up the App, or install or reconnect an installation.
    Install,
    PoolEdit,
    SelectInstallation,
    Disconnect,
    ForgetApp,
    PatSave,
    PatRemove,
    PatMode,
    /// Approve an agent's `request_github_repo` ask.
    GrantRepo,
}

impl GithubAction {
    const ALL: [GithubAction; 9] = [
        GithubAction::Install,
        GithubAction::PoolEdit,
        GithubAction::SelectInstallation,
        GithubAction::Disconnect,
        GithubAction::ForgetApp,
        GithubAction::PatSave,
        GithubAction::PatRemove,
        GithubAction::PatMode,
        GithubAction::GrantRepo,
    ];

    /// Changes every canvas shares (the App, its installation, the PAT),
    /// made from the default canvas only. A canvas's own repo pool and its
    /// agents' grants are changed where they apply.
    fn default_canvas_only(self) -> bool {
        !matches!(self, GithubAction::PoolEdit | GithubAction::GrantRepo)
    }

    /// The piece of the setup the action changes.
    fn resource(self) -> GithubResource {
        match self {
            GithubAction::Install
            | GithubAction::PoolEdit
            | GithubAction::SelectInstallation
            | GithubAction::Disconnect
            | GithubAction::GrantRepo => GithubResource::Installation,
            GithubAction::ForgetApp => GithubResource::App,
            GithubAction::PatSave | GithubAction::PatRemove | GithubAction::PatMode => {
                GithubResource::Pat
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GithubResource {
    Installation,
    App,
    Pat,
}

/// Where an action applies: the canvas it is made from.
#[derive(Debug, Clone, Copy)]
pub(in crate::api) struct GithubScope<'a> {
    pub(super) canvas_id: &'a str,
}

impl<'a> GithubScope<'a> {
    pub(in crate::api) fn of(state: &'a AppState) -> Self {
        Self {
            canvas_id: &state.config.github.canvas_id,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum Decision {
    Allow,
    Deny(DenyReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::api) enum DenyReason {
    /// Someone else connected what the action changes.
    NotConnector,
    /// The App, its installation and the PAT serve every canvas, so they are
    /// changed from the default canvas only (where GitHub's callbacks
    /// return, too).
    DefaultCanvasOnly,
}

impl DenyReason {
    /// The error `code` a refused request reports.
    pub(super) fn code(self) -> &'static str {
        match self {
            DenyReason::NotConnector => "github_not_manager",
            DenyReason::DefaultCanvasOnly => "github_default_canvas_only",
        }
    }
}

impl From<DenyReason> for ApiError {
    fn from(reason: DenyReason) -> Self {
        match reason {
            DenyReason::NotConnector => ApiError::new(
                StatusCode::FORBIDDEN,
                reason.code(),
                "Only whoever connected this GitHub setup can change it",
            ),
            DenyReason::DefaultCanvasOnly => ApiError::conflict(
                reason.code(),
                "Change the GitHub setup from the default canvas",
            ),
        }
    }
}

/// Whether `actor` may perform `action` in `scope`. Today's one rule: only
/// whoever connected what the action changes may (the installation, else
/// the App; the App; the PAT, else the installation, else the App, so a
/// first PAT cannot override someone else's App). With nobody recorded, or
/// that user deleted, anyone may: a known fail-open for legacy rows and
/// deleted connectors. Whoever may still makes every change but a pool edit
/// or a repo grant from the default canvas only.
pub(in crate::api) async fn authorize_github(
    state: &AppState,
    actor: &db::User,
    action: GithubAction,
    scope: GithubScope<'_>,
) -> Result<Decision, sqlx::Error> {
    let connector = connector(&state.pool, action.resource()).await?;
    Ok(decide(connector.as_deref(), actor, action, scope.canvas_id))
}

fn decide(
    connector: Option<&str>,
    actor: &db::User,
    action: GithubAction,
    canvas_id: &str,
) -> Decision {
    match connector {
        Some(id) if id != actor.id => {
            tracing::debug!(canvas = canvas_id, ?action, "GitHub change refused");
            Decision::Deny(DenyReason::NotConnector)
        }
        _ if action.default_canvas_only() && canvas_id != db::DEFAULT_CANVAS_ID => {
            Decision::Deny(DenyReason::DefaultCanvasOnly)
        }
        _ => Decision::Allow,
    }
}

/// `Err` with the refusal unless `actor` may perform `action` here.
pub(super) async fn require(
    state: &AppState,
    actor: &db::User,
    action: GithubAction,
) -> Result<(), ApiError> {
    match authorize_github(state, actor, action, GithubScope::of(state)).await? {
        Decision::Allow => Ok(()),
        Decision::Deny(reason) => Err(reason.into()),
    }
}

/// What `actor` may change here, one flag per [`GithubAction`], plus
/// `install_default`: whether they may install from the default canvas
/// (what a link there from another canvas offers).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub(super) struct GithubCapabilities {
    install: bool,
    pool_edit: bool,
    select_installation: bool,
    disconnect: bool,
    forget_app: bool,
    pat_save: bool,
    pat_remove: bool,
    pat_mode: bool,
    grant_repo: bool,
    install_default: bool,
}

impl GithubCapabilities {
    fn slot(&mut self, action: GithubAction) -> &mut bool {
        match action {
            GithubAction::Install => &mut self.install,
            GithubAction::PoolEdit => &mut self.pool_edit,
            GithubAction::SelectInstallation => &mut self.select_installation,
            GithubAction::Disconnect => &mut self.disconnect,
            GithubAction::ForgetApp => &mut self.forget_app,
            GithubAction::PatSave => &mut self.pat_save,
            GithubAction::PatRemove => &mut self.pat_remove,
            GithubAction::PatMode => &mut self.pat_mode,
            GithubAction::GrantRepo => &mut self.grant_repo,
        }
    }
}

/// Every action `actor` may perform here. Each resource's connector is read
/// once; one that cannot be read allows none of its actions.
pub(super) async fn capabilities(
    pool: &sqlx::SqlitePool,
    canvas_id: &str,
    actor: &db::User,
) -> GithubCapabilities {
    let installation = connector(pool, GithubResource::Installation).await;
    let app = connector(pool, GithubResource::App).await;
    let pat = connector(pool, GithubResource::Pat).await;
    let allowed = |action: GithubAction, canvas_id: &str| {
        let connector = match action.resource() {
            GithubResource::Installation => &installation,
            GithubResource::App => &app,
            GithubResource::Pat => &pat,
        };
        connector.as_ref().is_ok_and(|connector| {
            decide(connector.as_deref(), actor, action, canvas_id) == Decision::Allow
        })
    };
    let mut can = GithubCapabilities::default();
    for action in GithubAction::ALL {
        *can.slot(action) = allowed(action, canvas_id);
    }
    can.install_default = allowed(GithubAction::Install, db::DEFAULT_CANVAS_ID);
    can
}

/// Whoever connected `resource`: the PAT falls back to the installation,
/// and the installation to the App.
async fn connector(
    pool: &sqlx::SqlitePool,
    resource: GithubResource,
) -> Result<Option<String>, sqlx::Error> {
    if resource == GithubResource::Pat {
        let pat = db::get_github_pat(pool).await?;
        if let Some(id) = live_user(pool, pat.and_then(|p| p.connected_by_user_id)).await? {
            return Ok(Some(id));
        }
    }
    if resource != GithubResource::App {
        let installation = db::get_github_installation(pool).await?;
        if let Some(id) = live_user(pool, installation.and_then(|i| i.connected_by_user_id)).await?
        {
            return Ok(Some(id));
        }
    }
    let app = db::get_github_app(pool).await?;
    live_user(pool, app.and_then(|a| a.connected_by_user_id)).await
}

/// `id` if it names a user who still exists; a deleted connector must not
/// lock everyone out.
async fn live_user(
    pool: &sqlx::SqlitePool,
    id: Option<String>,
) -> Result<Option<String>, sqlx::Error> {
    match id {
        Some(id) => Ok(db::get_user(pool, &id).await?.map(|user| user.id)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(actions: &[GithubAction], install_default: bool) -> GithubCapabilities {
        let mut can = GithubCapabilities {
            install_default,
            ..Default::default()
        };
        for &action in actions {
            *can.slot(action) = true;
        }
        can
    }

    async fn save_installation(pool: &sqlx::SqlitePool, by: Option<&str>) {
        db::save_github_installation(pool, 7, "acct", None, "slug", "slug[bot]", None, None, by)
            .await
            .unwrap();
    }

    async fn user(pool: &sqlx::SqlitePool, name: &str) -> db::User {
        db::create_user(pool, name).await.unwrap()
    }

    #[tokio::test]
    async fn each_resource_answers_to_its_own_connector() {
        use GithubAction::*;
        let pool = crate::test_support::pool().await;
        let (alice, bob, carol) = (
            user(&pool, "alice").await,
            user(&pool, "bob").await,
            user(&pool, "carol").await,
        );
        db::save_github_app(
            &pool,
            1,
            "slug",
            None,
            b"key",
            None,
            None,
            None,
            None,
            Some(&bob.id),
        )
        .await
        .unwrap();
        save_installation(&pool, Some(&alice.id)).await;
        db::save_github_pat(&pool, b"token", "carol-gh", None, Some(&carol.id))
            .await
            .unwrap();

        let install = [Install, PoolEdit, SelectInstallation, Disconnect, GrantRepo];
        let pat = [PatSave, PatRemove, PatMode];
        let default = db::DEFAULT_CANVAS_ID;
        for (actor, canvas, expected, why) in [
            (&alice, default, caps(&install, true), "installation"),
            (&bob, default, caps(&[ForgetApp], false), "App"),
            (&carol, default, caps(&pat, false), "PAT"),
            (&alice, "other", caps(&[PoolEdit, GrantRepo], true), "pool"),
            (&bob, "other", caps(&[], false), "App off default"),
            (&carol, "other", caps(&[], false), "PAT off default"),
        ] {
            let got = capabilities(&pool, canvas, actor).await;
            assert_eq!(got, expected, "{why}");
        }
        for (action, refused, why) in [
            (Install, &bob, "bob cannot install"),
            (Disconnect, &carol, "carol cannot disconnect"),
            (ForgetApp, &alice, "alice cannot forget the App"),
            (PatSave, &alice, "alice cannot save a PAT"),
            (PatMode, &bob, "bob cannot switch PAT mode"),
        ] {
            let connector = connector(&pool, action.resource()).await.unwrap();
            let decision = decide(connector.as_deref(), refused, action, default);
            assert_eq!(decision, Decision::Deny(DenyReason::NotConnector), "{why}");
        }

        db::save_github_pat(&pool, b"token", "carol-gh", None, None)
            .await
            .unwrap();
        let every_shared = [&install[..], &pat[..]].concat();
        let got = capabilities(&pool, default, &alice).await;
        assert_eq!(got, caps(&every_shared, true), "PAT -> installation");

        save_installation(&pool, None).await;
        let everything = [&every_shared[..], &[ForgetApp]].concat();
        let got = capabilities(&pool, default, &bob).await;
        assert_eq!(got, caps(&everything, true), "both fall back to the App");
        let got = capabilities(&pool, default, &alice).await;
        assert_eq!(got, caps(&[], false), "alice no longer connects anything");
    }

    #[tokio::test]
    async fn an_unreadable_connector_clears_only_its_resource() {
        let pool = crate::test_support::pool().await;
        let alice = user(&pool, "alice").await;
        sqlx::query("DROP TABLE github_pat")
            .execute(&pool)
            .await
            .unwrap();
        let got = capabilities(&pool, db::DEFAULT_CANVAS_ID, &alice).await;
        let mut expected = caps(&GithubAction::ALL, true);
        expected.pat_save = false;
        expected.pat_remove = false;
        expected.pat_mode = false;
        assert_eq!(got, expected);
    }
}

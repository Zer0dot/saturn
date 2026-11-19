//! Who may change the GitHub setup. Every handler that changes it names its
//! [`GithubAction`] and asks [`authorize_github`]; the capabilities the
//! status and repository listings report come from the same function.
//! Later policies (per-user GitHub links, org roles) are added here only.

use crate::api::{db_error, error_response, AppState};
use crate::db;
use axum::http::StatusCode;
use axum::response::Response;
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

    fn into_response(self) -> Response {
        match self {
            DenyReason::NotConnector => error_response(
                StatusCode::FORBIDDEN,
                self.code(),
                "Only whoever connected this GitHub setup can change it",
            ),
            DenyReason::DefaultCanvasOnly => error_response(
                StatusCode::CONFLICT,
                self.code(),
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
    let pool = &state.pool;
    let connector = match action.resource() {
        GithubResource::Installation => installation_connector(pool).await?,
        GithubResource::App => app_connector(pool).await?,
        GithubResource::Pat => {
            let pat = db::get_github_pat(pool).await?;
            match live_user(pool, pat.and_then(|p| p.connected_by_user_id)).await? {
                Some(id) => Some(id),
                None => installation_connector(pool).await?,
            }
        }
    };
    Ok(match connector {
        Some(id) if id != actor.id => {
            tracing::debug!(canvas = scope.canvas_id, ?action, "GitHub change refused");
            Decision::Deny(DenyReason::NotConnector)
        }
        _ if action.default_canvas_only() && scope.canvas_id != db::DEFAULT_CANVAS_ID => {
            Decision::Deny(DenyReason::DefaultCanvasOnly)
        }
        _ => Decision::Allow,
    })
}

/// `Err` with the refusal unless `actor` may perform `action` here.
pub(super) async fn require(
    state: &AppState,
    actor: &db::User,
    action: GithubAction,
) -> Result<(), Response> {
    match authorize_github(state, actor, action, GithubScope::of(state)).await {
        Ok(Decision::Allow) => Ok(()),
        Ok(Decision::Deny(reason)) => Err(reason.into_response()),
        Err(e) => Err(db_error(e)),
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

/// Every action `actor` may perform here; an unreadable store allows none.
pub(super) async fn capabilities(state: &AppState, actor: &db::User) -> GithubCapabilities {
    let scope = GithubScope::of(state);
    let mut can = GithubCapabilities::default();
    for action in GithubAction::ALL {
        let decision = authorize_github(state, actor, action, scope).await;
        *can.slot(action) = matches!(decision, Ok(Decision::Allow));
    }
    let default = GithubScope {
        canvas_id: db::DEFAULT_CANVAS_ID,
    };
    let decision = authorize_github(state, actor, GithubAction::Install, default).await;
    can.install_default = matches!(decision, Ok(Decision::Allow));
    can
}

/// Whoever connected the installation, else whoever set up the App.
async fn installation_connector(pool: &sqlx::SqlitePool) -> Result<Option<String>, sqlx::Error> {
    let installation = db::get_github_installation(pool).await?;
    match live_user(pool, installation.and_then(|i| i.connected_by_user_id)).await? {
        Some(id) => Ok(Some(id)),
        None => app_connector(pool).await,
    }
}

async fn app_connector(pool: &sqlx::SqlitePool) -> Result<Option<String>, sqlx::Error> {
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

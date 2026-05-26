use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A human participant on the canvas. Mirrors Saturn's `User` schema (see
/// `docs/api/models.md` → User). Identity is persistent across Saturn restarts and
/// agent-visible (used as message senders, `ask_user` targets, etc.).
///
/// No `color` field — colors are visualizer-side state derived from the id
/// hash, only relevant once we render multiple humans (deferred).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: String,
    pub display_name: String,
    pub created_at: i64,
    /// IANA timezone name (e.g. `"America/New_York"`), surfaced by Saturn via
    /// `/me` and `/login`. Read by the `get_timezone` agent tool when
    /// resolving local-time scheduling requests. `None` until the visualizer
    /// detects + sends the browser zone.
    #[serde(default)]
    pub timezone: Option<String>,
}

/// Tracks the currently authenticated session, surfaced via context.
///
/// - `!bootstrap_complete` → first `/me` probe still in flight; render
///   neither LoginScreen nor app (body shows the dark backdrop only)
/// - `bootstrap_complete && user.is_none()` → render `LoginScreen`
/// - `bootstrap_complete && user.is_some()` → run main bootstrap, render
///   app shell
#[derive(Default, Clone)]
pub struct CurrentUserState {
    pub user: Option<User>,
    pub loading: bool,
    pub error: Option<String>,
    /// Flips to true after the initial `/me` probe resolves (success or
    /// error). Until then, both LoginScreen and the app shell stay hidden
    /// so the user doesn't see a brief "Sign in with Google" flash before
    /// the authenticated UI mounts.
    pub bootstrap_complete: bool,
}

/// Registry of every user known to this Saturn instance, keyed by id.
///
/// Allocated at bootstrap, populated lazily by `GET /users` once we need to
/// resolve sender names for multi-user message attribution. Empty for now —
/// single-user mode doesn't need it.
#[derive(Default, Clone)]
pub struct UsersState {
    #[allow(dead_code)] // populated by `fetch_users()` in the next phase
    pub users: HashMap<String, User>,
}

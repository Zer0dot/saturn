use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Human participant; mirrors Saturn's `User` schema. Persists across restarts,
/// agent-visible (sender, `ask_user` target). No `color` — derived from id hash.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: String,
    pub display_name: String,
    pub created_at: i64,
    /// IANA tz name (from `/me`/`/login`), read by `get_timezone`; None pre-sync.
    #[serde(default)]
    pub timezone: Option<String>,
}

/// Current authenticated session. `!bootstrap_complete` → `/me` in flight,
/// render nothing; complete + no user → LoginScreen; complete + user → app.
#[derive(Default, Clone)]
pub struct CurrentUserState {
    pub user: Option<User>,
    pub history_sync_viewer: Option<String>,
    pub history_denied_at: Option<u64>,
    pub loading: bool,
    pub error: Option<String>,
    /// True after the initial `/me` probe resolves (success or error); until
    /// then both LoginScreen and app shell stay hidden (no sign-in flash).
    pub bootstrap_complete: bool,
}

impl CurrentUserState {
    pub fn apply_rename(&mut self, user: User) {
        if self
            .user
            .as_ref()
            .is_some_and(|current| current.id == user.id)
        {
            self.user = Some(user);
        }
    }

    pub fn sign_in(&mut self, user: User, history_sync: bool) {
        self.history_sync_viewer = history_sync.then(|| user.id.clone());
        self.history_denied_at = None;
        self.user = Some(user);
        self.error = None;
    }
}

/// Registry of users keyed by id; empty single-user, lazily filled via `GET /users`.
#[derive(Default, Clone)]
pub struct UsersState {
    pub users: HashMap<String, User>,
}

use dioxus::prelude::*;

use super::api::{self, GithubStatus};
use crate::models::{CurrentUserState, GithubCanGrant};

pub(crate) const PURPOSE: &str = "github_repo_grant";

#[derive(Default)]
pub(crate) struct GrantState {
    user: Option<String>,
    session: u64,
    request: u64,
    grant: GithubCanGrant,
}

impl GrantState {
    fn sync_user(&mut self, user: Option<&str>) -> bool {
        if self.user.as_deref() == user {
            return false;
        }
        self.user = user.map(str::to_owned);
        self.session += 1;
        self.grant = GithubCanGrant::default();
        true
    }

    fn for_user(&self, user: Option<&str>) -> GithubCanGrant {
        if user.is_some() && self.user.as_deref() == user {
            self.grant
        } else {
            GithubCanGrant::default()
        }
    }

    fn begin(&mut self, user: &str, checking: bool) -> (u64, u64) {
        self.sync_user(Some(user));
        if checking {
            self.grant = GithubCanGrant::Checking;
        }
        self.request += 1;
        (self.session, self.request)
    }

    fn finish(&mut self, stamp: (u64, u64), value: Option<bool>) {
        if stamp == (self.session, self.request) {
            self.grant = match value {
                Some(true) => GithubCanGrant::Allowed,
                Some(false) => GithubCanGrant::Denied,
                None => GithubCanGrant::Unknown,
            };
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct GithubGrantStatus {
    state: Signal<GrantState>,
    user: Signal<CurrentUserState>,
}

impl GithubGrantStatus {
    pub fn new(user: Signal<CurrentUserState>) -> Self {
        Self {
            state: Signal::new(GrantState::default()),
            user,
        }
    }

    pub fn sync_user(mut self, user: Option<&str>) -> bool {
        self.state.write().sync_user(user)
    }

    pub fn read(self) -> GithubCanGrant {
        self.state
            .read()
            .for_user(self.user.read().user.as_ref().map(|user| user.id.as_str()))
    }

    pub fn peek(self) -> GithubCanGrant {
        self.state
            .peek()
            .for_user(self.user.peek().user.as_ref().map(|user| user.id.as_str()))
    }

    fn begin(mut self, checking: bool) -> Option<(String, (u64, u64))> {
        let user = self.user.peek().user.as_ref()?.id.clone();
        let stamp = self.state.write().begin(&user, checking);
        Some((user, stamp))
    }

    async fn fetch_started(
        mut self,
        user: String,
        stamp: (u64, u64),
        force: bool,
    ) -> Result<GithubStatus, String> {
        let result = api::fetch_github_status(force).await;
        if self.state.peek().session != stamp.0
            || self.user.peek().user.as_ref().is_none_or(|u| u.id != user)
        {
            return Err("GitHub session changed".into());
        }
        self.state
            .write()
            .finish(stamp, result.as_ref().ok().and_then(|s| s.can.grant_repo));
        result
    }

    pub async fn fetch(self, force: bool) -> Result<GithubStatus, String> {
        let (user, stamp) = self
            .begin(false)
            .ok_or_else(|| "GitHub status requires a signed-in user".to_string())?;
        self.fetch_started(user, stamp, force).await
    }

    pub fn refresh_for_ask(self) {
        let Some((user, stamp)) = self.begin(true) else {
            return;
        };
        wasm_bindgen_futures::spawn_local(async move {
            let _ = self.fetch_started(user, stamp, false).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grant_cannot_cross_login_even_for_the_same_user() {
        let mut state = GrantState::default();
        let first = state.begin("alice", false);
        state.finish(first, Some(false));
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Denied);
        assert_eq!(state.for_user(Some("bob")), GithubCanGrant::Unknown);
        let stale = state.begin("alice", false);
        assert!(state.sync_user(None));
        assert!(state.sync_user(Some("alice")));
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Unknown);
        state.finish(stale, Some(true));
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Unknown);
    }

    #[test]
    fn grant_uses_only_the_newest_status_read() {
        let mut state = GrantState::default();
        let old = state.begin("alice", false);
        let new = state.begin("alice", false);
        state.finish(new, Some(false));
        state.finish(old, Some(true));
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Denied);
        let unavailable = state.begin("alice", true);
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Checking);
        state.finish(old, Some(true));
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Checking);
        state.finish(unavailable, None);
        assert_eq!(state.for_user(Some("alice")), GithubCanGrant::Unknown);
    }
}

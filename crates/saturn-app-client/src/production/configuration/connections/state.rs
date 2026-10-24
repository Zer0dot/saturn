use super::super::{
    providers::Guards,
    sections::{SectionSession, SectionTarget},
};
use crate::models::{HostGrantEntry, WebSearchStatus};
use crate::net::api::{GithubRepoList, GithubStatus};
use saturn_app_client::surfaces::settings::providers::FormStatus;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
pub struct Snapshot {
    pub search: WebSearchStatus,
    pub github: GithubStatus,
    pub hosts: Vec<HostGrantEntry>,
}
#[derive(Clone, Default)]
pub struct Pool {
    pub canonical: Option<GithubRepoList>,
    pub baseline: Option<GithubRepoList>,
    pub selected: BTreeSet<i64>,
    pub error: Option<String>,
    pub loading: bool,
}
#[derive(Clone, Default)]
pub struct State {
    pub session: Option<SectionSession>,
    pub snapshot: Option<Snapshot>,
    pub guards: Guards,
    pub loading: bool,
    pub generation: u64,
    pub error: Option<String>,
    pub keys: BTreeMap<String, String>,
    pub organization: String,
    pub pool: Pool,
}
impl State {
    pub fn apply_pool(&mut self, fresh: GithubRepoList) {
        if self
            .guards
            .targets
            .get("github:pool")
            .is_none_or(|target| !target.dirty)
        {
            self.pool.selected = pool_selection(&fresh);
            self.pool.baseline = Some(fresh.clone());
        }
        self.pool.canonical = Some(fresh);
        self.pool.error = None;
    }
    pub fn reset_session(&mut self, session: Option<SectionSession>) {
        *self = Self {
            session,
            ..Default::default()
        };
    }
    pub fn status(&self, id: &str) -> FormStatus {
        let target = self.guards.targets.get(id).cloned().unwrap_or_default();
        FormStatus {
            pending: self.guards.busy() || self.loading,
            dirty: target.dirty,
            error: target.error,
            note: target.note,
        }
    }
    pub fn targets(&self) -> Vec<SectionTarget> {
        self.guards
            .targets
            .iter()
            .map(|(id, target)| SectionTarget {
                id: id.clone(),
                label: label(id),
                dirty: target.dirty,
                pending: target.pending,
                needs_guard: target.unknown,
                error: target.error.clone(),
            })
            .collect()
    }
    pub fn discard(&mut self, id: &str) -> bool {
        if !self.guards.discard(id) {
            return false;
        }
        self.keys.remove(id);
        if id == "github:pool" {
            self.pool.baseline = self.pool.canonical.clone();
            self.pool.selected = self
                .pool
                .canonical
                .as_ref()
                .map(|data| {
                    data.repositories
                        .iter()
                        .filter(|repo| repo.in_pool)
                        .map(|repo| repo.id)
                        .collect()
                })
                .unwrap_or_default();
        }
        true
    }
}
fn label(id: &str) -> String {
    if id.starts_with("search:") {
        "Web search setting".into()
    } else if id == "github:pat" {
        "GitHub personal access token".into()
    } else if id == "github:pool" {
        "GitHub repository pool".into()
    } else if id.starts_with("host:") {
        "Agent private-host grant".into()
    } else {
        "GitHub connection".into()
    }
}
pub fn host_target(agent: &str, host: &str) -> String {
    format!("host:{agent}:{}:{host}", host.len())
}
pub fn pool_selection(pool: &GithubRepoList) -> BTreeSet<i64> {
    pool.repositories
        .iter()
        .filter(|repo| repo.in_pool)
        .map(|repo| repo.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_replacement_erases_pat_search_keys_and_repository_drafts() {
        let mut state = State::default();
        state
            .keys
            .insert("github:pat".into(), "synthetic-secret".into());
        state
            .keys
            .insert("search:exa".into(), "synthetic-secret".into());
        state.pool.selected.insert(1);
        state.guards.edit("github:pool", true);
        state.reset_session(None);
        assert!(state.keys.is_empty());
        assert!(state.pool.selected.is_empty());
        assert!(state.targets().is_empty());
    }
    #[test]
    fn pool_refresh_preserves_dirty_selection_and_original_conflict_baseline() {
        use crate::net::api::GithubRepoItem;
        let pool = |selected| GithubRepoList {
            selection_active: true,
            repositories: vec![
                GithubRepoItem {
                    id: 1,
                    full_name: "synthetic/one".into(),
                    in_pool: selected == 1,
                },
                GithubRepoItem {
                    id: 2,
                    full_name: "synthetic/two".into(),
                    in_pool: selected == 2,
                },
            ],
        };
        let mut state = State::default();
        state.apply_pool(pool(1));
        state.pool.selected.clear();
        state.pool.selected.insert(2);
        state.guards.edit("github:pool", true);
        state.apply_pool(pool(2));
        assert_eq!(
            pool_selection(state.pool.baseline.as_ref().unwrap()),
            [1].into_iter().collect()
        );
        assert_eq!(state.pool.selected, [2].into_iter().collect());
        assert!(state.discard("github:pool"));
        assert_eq!(
            pool_selection(state.pool.baseline.as_ref().unwrap()),
            [2].into_iter().collect()
        );
    }
    #[test]
    fn host_targets_do_not_alias_with_delimiters_in_host() {
        assert_ne!(host_target("a", "b:c"), host_target("a:b", "c"));
    }
    #[test]
    fn pat_discard_does_not_discard_pool_or_pending_grant() {
        let mut state = State::default();
        state
            .keys
            .insert("github:pat".into(), "synthetic-secret".into());
        state.guards.edit("github:pat", true);
        state.guards.edit("github:pool", true);
        state.guards.begin("host:a:1:b");
        assert!(state.discard("github:pat"));
        assert!(state.keys.is_empty());
        assert!(state.guards.targets["github:pool"].dirty);
        assert!(state.guards.busy());
    }
}

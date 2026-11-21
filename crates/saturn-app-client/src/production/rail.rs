//! Rail loaders: the user's send-ordered Recent (`GET /me/recent`) and the
//! canvas wait graph (`GET /work`) whose cycles surface as stuck agents under
//! Needs you. SSE keeps both live (see `net/sse`); these effects only refetch
//! when SSE marks them stale or the session changes.

use crate::models::{CurrentUserState, RecentSendsState, WorkState};
use dioxus::prelude::*;
use std::collections::BTreeSet;

/// Server rows fetched; the rail shows the first five that resolve to live agents.
const RECENT_FETCH_LIMIT: u32 = 20;
/// Coalesces bursts of `callback.created` / `agent.ask_agent` into one `/work` read.
const WORK_REFETCH_DEBOUNCE_MS: u32 = 250;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct RailProjection {
    /// Agents in a circular wait, sorted by id.
    pub stuck: Vec<String>,
    /// Newest send first; never reordered by selection or background traffic.
    pub recent: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) struct WaitProjection {
    pub pairs: Memo<BTreeSet<(String, String)>>,
    pub stuck: Memo<BTreeSet<String>>,
}

pub(super) fn use_wait_projection(work: Option<Signal<WorkState>>) -> WaitProjection {
    let pairs = use_memo(move || {
        work.map(|work| {
            work.read()
                .graph
                .pairs()
                .into_iter()
                .map(|(from, to)| (from.to_owned(), to.to_owned()))
                .collect()
        })
        .unwrap_or_default()
    });
    let stuck = use_memo(move || {
        // Cycles depend only on distinct directed pairs, not callback counts,
        // fetch bookkeeping, or labels on the current graph.
        let _pairs = pairs.read();
        #[cfg(test)]
        CYCLE_RUNS.with(|runs| runs.set(runs.get() + 1));
        work.map(|work| work.peek().graph.stuck_agents())
            .unwrap_or_default()
    });
    WaitProjection { pairs, stuck }
}

#[cfg(test)]
thread_local! {
    pub(super) static CYCLE_RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn use_rail(wait: WaitProjection) -> RailProjection {
    let current_user = use_context::<Signal<CurrentUserState>>();
    let mut recent = use_context::<Signal<RecentSendsState>>();
    let mut work = use_context::<Signal<WorkState>>();
    // Memos, not the signals: the loaders write these signals and must not
    // re-trigger themselves.
    let recent_stale = use_memo(move || recent.read().stale);
    let work_stale = use_memo(move || work.read().stale);
    let session = use_memo(move || signed_in(&current_user.read()));

    use_effect(move || {
        let _stale = recent_stale();
        let Some(user_id) = session() else {
            return;
        };
        let ticket = recent.write().begin_fetch(&user_id);
        spawn(async move {
            if let Ok(rows) = crate::net::api::fetch_recent_sends(RECENT_FETCH_LIMIT).await {
                let agents = rows.into_iter().map(|row| row.agent_id).collect();
                recent.write().apply_fetch(ticket, &user_id, agents);
            }
        });
    });

    use_effect(move || {
        let stale = work_stale();
        if session().is_none() {
            return;
        }
        spawn(async move {
            gloo_timers::future::TimeoutFuture::new(WORK_REFETCH_DEBOUNCE_MS).await;
            if work.peek().stale != stale {
                return; // A newer invalidation owns the refetch.
            }
            let ticket = work.write().graph.begin_fetch();
            if let Ok(snapshot) = crate::net::api::fetch_work().await {
                work.write().graph.apply_snapshot(ticket, snapshot);
            }
        });
    });

    let stuck = wait.stuck.read().iter().cloned().collect();
    let recent = recent.read().agents.clone();
    RailProjection { stuck, recent }
}

fn signed_in(auth: &CurrentUserState) -> Option<String> {
    (auth.bootstrap_complete && !auth.loading)
        .then(|| auth.user.as_ref().map(|user| user.id.clone()))
        .flatten()
}

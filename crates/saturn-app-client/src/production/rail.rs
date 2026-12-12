//! Rail loaders: the user's send-ordered Recent (`GET /me/recent`) and the
//! canvas wait graph (`GET /work`) for the Work Map. SSE keeps both live
//! (see `net/sse`); refetch when they go stale or the session changes.

use crate::models::{CurrentUserState, RecentSendsState, WorkState};
use dioxus::prelude::*;
use saturn_app_client::work_graph::FetchTicket;

/// Server rows fetched; the rail shows the first five that resolve to live agents.
const RECENT_FETCH_LIMIT: u32 = 20;
/// Coalesces bursts of `callback.created` / `agent.ask_agent` into one `/work` read.
const WORK_REFETCH_DEBOUNCE_MS: u32 = 250;

struct PendingWork {
    work: Signal<WorkState>,
    ticket: Option<FetchTicket>,
}

// A failed read or a dropped loader must release its SSE removal set.
impl Drop for PendingWork {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            if let Ok(mut work) = self.work.try_write() {
                work.graph.cancel_fetch(ticket);
            }
        }
    }
}

pub(super) fn use_rail_data() -> Vec<String> {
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
            let mut pending = PendingWork {
                work,
                ticket: Some(ticket),
            };
            if let Ok(snapshot) = crate::net::api::fetch_work().await {
                pending.ticket = None;
                work.write().graph.apply_snapshot(ticket, snapshot);
            }
        });
    });

    let recent_ids = recent.read().agents.clone();
    recent_ids
}

fn signed_in(auth: &CurrentUserState) -> Option<String> {
    (auth.bootstrap_complete && !auth.loading)
        .then(|| auth.user.as_ref().map(|user| user.id.clone()))
        .flatten()
}

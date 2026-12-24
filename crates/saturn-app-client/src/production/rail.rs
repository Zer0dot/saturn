//! Loads the canvas wait graph (`GET /work`) for the Work Map. SSE keeps it
//! live (see `net/sse`); refetch when it goes stale or the session changes.

use crate::models::{CurrentUserState, RecentSendsState, WorkState};
use dioxus::prelude::*;
use saturn_app_client::work_graph::FetchTicket;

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
    let recent = use_context::<Signal<RecentSendsState>>();
    let mut work = use_context::<Signal<WorkState>>();
    // A memo, not the signal: the loader must not re-trigger itself.
    let work_stale = use_memo(move || work.read().stale);
    let session = use_memo(move || super::navigation::authenticated_user(&current_user.read()));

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

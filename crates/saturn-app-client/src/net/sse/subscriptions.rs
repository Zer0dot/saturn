use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;

use super::SseSignals;

const RETRY_MS: u32 = 2_000;

/// Sends the wanted set when the server does not have it yet. Requests may
/// overlap: only the newest revision counts on either side.
pub(crate) fn sync_subscriptions(mut ctx: SseSignals) {
    let Some(request) = ctx.warm.write().next_request() else {
        return;
    };
    wasm_bindgen_futures::spawn_local(async move {
        match crate::net::api::put_subscriptions(&request).await {
            Ok(agent_ids) => settle(ctx, request.revision, agent_ids),
            Err(status) if retryable(status) => {
                TimeoutFuture::new(RETRY_MS).await;
                ctx.warm.write().fail(request.revision);
                sync_subscriptions(ctx);
            }
            Err(_) => {}
        }
    });
}

/// A refusal stands: a newer request or the next reset owns the set.
fn retryable(status: Option<u16>) -> bool {
    status.is_none_or(|status| status >= 500)
}

pub(super) fn settle(mut ctx: SseSignals, revision: u64, agent_ids: Vec<String>) {
    let Some(settled) = ctx.warm.write().settle(revision, agent_ids) else {
        return;
    };
    if !settled.removed.is_empty() {
        let mut streaming = ctx.streaming.write();
        let mut history = ctx.history_stream.write();
        for id in &settled.removed {
            streaming.clear(id);
            history.release(id);
        }
    }
    if settled.added {
        // Rows committed before the server registered the agent were not sent.
        ctx.history_stream.write().check_revision += 1;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_lost_reply_or_a_server_failure_sends_the_set_again() {
        for status in [None, Some(500), Some(502), Some(503)] {
            assert!(super::retryable(status), "{status:?}");
        }
        for status in [400, 401, 403, 404, 409] {
            assert!(!super::retryable(Some(status)), "{status}");
        }
    }
}

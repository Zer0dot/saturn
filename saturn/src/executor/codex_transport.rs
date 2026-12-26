//! What only requests to the Codex backend of a ChatGPT sign-in need: two
//! headers, and a new token when it refuses the one they carry.

use super::llm_retry::{unwrap_stream, RetryScope};
use super::ExecutorContext;
use crate::codex_oauth::ACCOUNT_HEADER;
use crate::config::Destination;
use crate::db;
use crate::interrupt::InterruptCause;
use crate::user_store_sync::UserStoreSync;
use genai::chat::{ChatFrameSink, ChatOptions, FrameCtx, RawFrameRef};
use reqwest::header::HeaderMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::watch;

const TURN_STATE: &str = "x-codex-turn-state";

/// Names the account whose token `to` holds.
pub(crate) fn with_account(mut options: ChatOptions, to: &Destination) -> ChatOptions {
    if let Some(account) = to.codex_account() {
        let headers = options.extra_headers.get_or_insert_default();
        headers.merge((ACCOUNT_HEADER, account));
    }
    options
}

/// The first routing state that Codex gave a turn, which the turn's later
/// requests to that account return. Never store it or key it by `session-id`:
/// forks share their parent's.
#[derive(Default)]
pub(super) struct TurnState {
    issuer: Option<String>,
    first: Arc<OnceLock<String>>,
}

impl TurnState {
    /// Learns the state from answers to `options`, which go to `to`.
    pub fn observe(&mut self, options: &mut ChatOptions, to: &Destination) {
        if self.issuer != to.binding {
            *self = Self {
                issuer: to.binding.clone(),
                ..Self::default()
            };
        }
        // Without a known account, a change of accounts would go unnoticed.
        if to.codex_account().is_some() {
            options.raw_frame_sink = Some(Arc::new(Observer {
                first: self.first.clone(),
                inner: options.raw_frame_sink.take(),
            }));
        }
    }

    pub fn replay(&self, options: &mut ChatOptions) {
        if let Some(state) = self.first.get() {
            let headers = options.extra_headers.get_or_insert_default();
            headers.merge((TURN_STATE, state.as_str()));
        }
    }
}

struct Observer {
    first: Arc<OnceLock<String>>,
    inner: Option<Arc<dyn ChatFrameSink>>,
}

impl ChatFrameSink for Observer {
    fn on_response_headers(&self, _: &FrameCtx, headers: &HeaderMap) {
        let state = headers.get(TURN_STATE).and_then(|it| it.to_str().ok());
        if let Some(state) = state {
            let _ = self.first.set(state.to_owned());
        }
    }

    fn on_frame(&self, ctx: &FrameCtx, frame: RawFrameRef<'_>) {
        if let Some(inner) = &self.inner {
            inner.on_frame(ctx, frame);
        }
    }
}

/// Whether Codex refused the token of a request to `to`.
pub(crate) fn refuses_token(error: &genai::Error, to: &Destination) -> bool {
    let status = unwrap_stream(error).status();
    to.is_codex() && status.is_some_and(|status| status.as_u16() == 401)
}

/// Has the token that `refused` holds renewed. Whether `route` then finds
/// another one.
pub(crate) async fn renew_token(
    store: &UserStoreSync,
    refused: &Destination,
    route: impl Fn() -> Destination,
) -> bool {
    let Some(token) = refused.codex_token() else {
        return false;
    };
    store.renew_codex_token(token.clone()).await;
    route().codex_token() != Some(token)
}

/// What a turn or a compaction does about a token that Codex refused.
pub(super) enum Renewal {
    Retry,
    Interrupted(InterruptCause),
    /// Only a new sign-in can help.
    SignedOut,
    /// There is no other token to try, but there may be later.
    Failed,
}

impl ExecutorContext {
    pub(super) async fn renew_codex_token(
        &self,
        refused: &Destination,
        scope: RetryScope,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Renewal {
        let renewed = tokio::select! {
            biased;
            cause = scope.wait(interrupt_rx) => return Renewal::Interrupted(cause),
            renewed = renew_token(&self.user_store, refused, || self.destination()) => renewed,
        };
        if renewed {
            return Renewal::Retry;
        }
        match db::get_codex_auth(&self.pool).await {
            Ok(Some(sign_in)) if sign_in.refresh_failed => Renewal::SignedOut,
            _ => Renewal::Failed,
        }
    }
}

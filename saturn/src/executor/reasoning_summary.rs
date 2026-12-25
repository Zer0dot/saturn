//! OpenAI rejects a request for a reasoning summary until the key's
//! organization is verified, so refusals are remembered per key and model.

use super::llm_retry::unwrap_stream;
use super::ExecutorContext;
use genai::adapter::AdapterKind;
use genai::chat::{ChatOptions, ReasoningEffort};
use genai::resolver::AuthData;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};

type KeyDigest = [u8; 32];

/// The key that was refused and the model, without a wire namespace.
type Refusal = (KeyDigest, String);

static REFUSED: Mutex<BTreeSet<Refusal>> = Mutex::new(BTreeSet::new());

fn refused() -> MutexGuard<'static, BTreeSet<Refusal>> {
    REFUSED.lock().unwrap_or_else(|e| e.into_inner())
}

fn digest(key: &str) -> KeyDigest {
    Sha256::digest(key).into()
}

/// Records a refusal. Call only once the resend without a summary worked: a
/// request that still fails had another cause.
pub(super) fn remember(refusal: Refusal) {
    refused().insert(refusal);
}

/// Lets turns on `key` ask every model for a summary again.
pub(crate) fn forget(key: &str) {
    let key = digest(key);
    refused().retain(|(refused, _)| *refused != key);
}

/// Mirrors when genai adds `reasoning.summary` to a request.
fn asks_for_summary(model: &str, options: &ChatOptions) -> bool {
    let body = options.extra_body.as_ref();
    crate::config::uses_openai_responses(model)
        && options.capture_reasoning_content == Some(true)
        && body.is_none_or(|body| body.get("reasoning").is_none())
}

/// Replaces the `reasoning` object genai builds; turning reasoning capture off
/// would also stop encrypted reasoning.
fn omit_summary(options: &mut ChatOptions) {
    let reasoning = match &options.reasoning_effort {
        Some(ReasoningEffort::Zero) => json!({"effort": "none"}),
        Some(effort) => json!({"effort": effort.as_keyword()}),
        None => json!({}),
    };
    options.extra_body.get_or_insert_with(|| json!({}))["reasoning"] = reasoning;
}

impl ExecutorContext {
    /// What to remember if this turn's key and model refuse a summary.
    fn summary_refusal(&self) -> Option<Refusal> {
        let (AuthData::Key(key) | AuthData::FromEnv(key)) = crate::config::resolve_byok_auth(
            &self.overrides(),
            &self.provider_keys,
            self.model.as_str(),
            AdapterKind::OpenAIResp,
        )?
        else {
            return None;
        };
        let model = crate::model_discovery::without_openai_wire(&self.model);
        Some((digest(&key), model.to_string()))
    }

    pub(super) fn without_refused_summary(&self, mut options: ChatOptions) -> ChatOptions {
        if asks_for_summary(&self.model, &options)
            && self
                .summary_refusal()
                .is_some_and(|refusal| refused().contains(&refusal))
        {
            omit_summary(&mut options);
        }
        options
    }

    /// When `error` refuses the summary that `options` ask for, removes it so
    /// they can be resent; returns the refusal to remember if that works.
    pub(super) fn drop_refused_summary(
        &self,
        error: &genai::Error,
        options: &mut ChatOptions,
    ) -> Option<Refusal> {
        let named = matches!(
            unwrap_stream(error),
            genai::Error::HttpError { status, body, .. }
                if status.as_u16() == 400 && body.contains("reasoning.summary")
        );
        if !named || !asks_for_summary(&self.model, options) {
            return None;
        }
        let refusal = self.summary_refusal()?;
        omit_summary(options);
        Some(refusal)
    }
}

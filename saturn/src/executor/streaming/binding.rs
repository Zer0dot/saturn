//! Anthropic prefix recovery belongs to one conversation, not its cache key.
use crate::context::Transcript;
use crate::{config, db, provider_keys::ProviderName};
use genai::chat::{ChatOptions, ChatRequest};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

const BETA: &str = "thinking-binding-controls-2026-08-01";

pub(super) fn eligible(model: &str, overrides: &config::ModelOverridesMap) -> bool {
    matches!(
        model.strip_prefix("anthropic::").unwrap_or(model),
        "claude-opus-5-6" | "claude-sonnet-5-6"
    ) && config::resolve_dispatch_provider(overrides, model) == Some(ProviderName::Anthropic)
        && overrides.get(model).is_none_or(|entry| {
            !entry.retired
                && !entry.deny
                && entry.resolved_key.is_none()
                && entry.endpoint.is_none()
        })
}

pub(super) fn mismatch(error: &genai::Error) -> bool {
    let genai::Error::HttpError { status, body, .. } = super::llm_retry::unwrap_stream(error)
    else {
        return false;
    };
    status.as_u16() == 400
        && serde_json::from_str::<Value>(body).is_ok_and(|body| {
            let error = &body["error"];
            error["type"] == "invalid_request_error"
                && error["message"]
                    .as_str()
                    .is_some_and(|s| s.contains("The block is bound to a different conversation"))
        })
}

pub(super) enum Binding {
    Off,
    Strict,
    Recovery(Arc<Mutex<Option<Vec<String>>>>),
}

impl Binding {
    pub fn strict(options: &mut ChatOptions) -> Self {
        let Some(body) = options
            .extra_body
            .as_mut()
            .filter(|b| b["thinking"]["type"] == "adaptive")
        else {
            return Self::Off;
        };
        let headers = options.extra_headers.get_or_insert_default();
        if let Some((_, value)) = headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        {
            value.push(',');
            value.push_str(BETA);
        } else {
            headers.merge(("anthropic-beta", BETA));
        }
        body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior":"error"});
        Self::Strict
    }

    pub fn recover(options: &mut ChatOptions) -> Self {
        options.extra_body.as_mut().unwrap()["thinking"]["block_binding"]
            ["prefix_mismatch_behavior"] = json!("drop_block");
        let report = Arc::new(Mutex::new(None));
        let paths = report.clone();
        *options = std::mem::take(options).with_raw_frame_fn(move |_, frame| {
            if !matches!(frame.event, Some("message_start" | "message_delta")) {
                return;
            }
            let Some(data) = frame.json() else { return };
            // A fallback's final report replaces message_start, even if empty.
            if let Some(entries) = data
                .get("input_transformations")
                .or_else(|| data["message"].get("input_transformations"))
                .or_else(|| data["delta"].get("input_transformations"))
            {
                *paths.lock().unwrap() = prefix_drops(entries);
            }
        });
        Self::Recovery(report)
    }

    pub fn begin_attempt(&self) {
        if let Self::Recovery(report) = self {
            *report.lock().unwrap() = None;
        }
    }

    pub async fn commit(
        &self,
        pool: &db::SqlitePool,
        id: &str,
        chat: &ChatRequest,
        transcript: &mut Transcript,
    ) {
        let Self::Recovery(report) = self else {
            return;
        };
        let paths = report.lock().unwrap().take();
        let Some(digests) = paths
            .as_deref()
            .and_then(|p| crate::reasoning::confirmed_drops(chat, p))
            .filter(|d| !d.is_empty())
        else {
            warn!(
                agent_id = id,
                "No verifiable Anthropic prefix drops; retaining strict replay"
            );
            return;
        };
        // The provider already completed. Never replay its output because a
        // local write failed; apply the filter in memory and stay strict.
        match db::record_thinking_drops(pool, id, &digests).await {
            Ok(new) => info!(
                agent_id = id,
                new,
                repeated = digests.len() - new,
                "Anthropic prefix-invalid thinking excluded"
            ),
            Err(_) => warn!(
                agent_id = id,
                count = digests.len(),
                "Could not persist Anthropic exclusions; filtered this turn only"
            ),
        }
        transcript
            .edit(|messages| crate::reasoning::exclude_thinking(messages, &digests))
            .await;
    }
}

fn prefix_drops(entries: &Value) -> Option<Vec<String>> {
    entries
        .as_array()?
        .iter()
        .filter(|e| e["type"] == "thinking_dropped" && e["reason"] == "prefix_binding_mismatch")
        .map(|e| e["path"].as_str().map(str::to_owned))
        .collect()
}

#[cfg(test)]
mod tests;

//! Reasoning that a provider no longer takes back. Recovery belongs to one
//! conversation, not its cache key.
pub(super) mod openai;

use crate::config::{self, Destination};
use crate::context::Transcript;
use crate::prefix::{BindingMode, Prefix};
use crate::{db, provider_keys::ProviderName, reasoning};
use genai::chat::{ChatOptions, ChatRequest};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

const BETA: &str = "thinking-binding-controls-2026-08-01";

/// The models that bind their thinking to one conversation.
const BOUND: [&str; 9] = [
    "claude-fable-5-1",
    "claude-fable-5-2",
    "claude-mythos-5-1",
    "claude-mythos-5-2",
    "claude-opus-5-5",
    "claude-opus-5-6",
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
    "claude-haiku-5-5",
];

fn is_bound(model: &str) -> bool {
    let name = model.strip_prefix("anthropic::").unwrap_or(model);
    let is_date = |rest: &str| rest.bytes().all(|byte| byte.is_ascii_digit());
    BOUND.iter().any(|id| match name.strip_prefix(id) {
        Some("") => true,
        Some(rest) => rest.strip_prefix('-').is_some_and(is_date),
        None => false,
    })
}

pub(super) fn eligible(model: &str, overrides: &config::ModelOverridesMap) -> bool {
    is_bound(model)
        && config::resolve_dispatch_provider(overrides, model) == Some(ProviderName::Anthropic)
        && overrides
            .get(model)
            .is_none_or(|entry| !entry.retired && !entry.deny && entry.endpoint.is_none())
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

/// What the newest answer says it left out of the request, and which turns'
/// reasoning it could use.
#[derive(Clone, Default)]
pub(super) struct Report(Arc<Mutex<Option<(Value, Value)>>>);

impl Report {
    pub fn observe(options: &mut ChatOptions) -> Self {
        const KEY: &str = "input_transformations";
        let report = Self::default();
        let newest = report.clone();
        *options = std::mem::take(options).with_raw_frame_fn(move |_, frame| {
            if frame.index == 0 {
                newest.take();
            }
            if !frame.data.contains(KEY) {
                return;
            }
            let Some(data) = frame.json() else { return };
            // A fallback's final report replaces message_start's, even if empty.
            let places = [&data, &data["message"], &data["delta"], &data["response"]];
            let told =
                |at: &&Value| Some((at.get(KEY)?.clone(), at["reasoning"]["context"].clone()));
            if let Some(told) = places.iter().find_map(told) {
                *newest.0.lock().unwrap() = Some(told);
            }
        });
        report
    }

    fn take(&self) -> Option<(Value, Value)> {
        self.0.lock().unwrap().take()
    }
}

pub(super) enum Binding {
    Off,
    Strict,
    Recovery(Report),
}

impl Binding {
    pub fn new(mode: BindingMode, options: &mut ChatOptions) -> Self {
        match (Self::strict(options), mode) {
            (Self::Strict, BindingMode::DropBlock) => Self::recover(options),
            (binding, _) => binding,
        }
    }

    fn strict(options: &mut ChatOptions) -> Self {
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
        Self::Recovery(Report::observe(options))
    }

    /// Whether the provider read all of the request, as far as it says.
    pub fn dropped_nothing(&self) -> bool {
        let Self::Recovery(report) = self else {
            return true;
        };
        matches!(&*report.0.lock().unwrap(), Some((Value::Array(entries), _)) if entries.is_empty())
    }

    /// Excludes what the provider dropped. If its report cannot say what that
    /// is, the epoch's later requests let it drop the same blocks again.
    pub async fn commit(
        &self,
        pool: &db::SqlitePool,
        id: &str,
        chat: &ChatRequest,
        prefix: &mut Prefix,
        transcript: &mut Transcript,
    ) {
        let Self::Recovery(report) = self else {
            return;
        };
        let paths = report
            .take()
            .and_then(|(entries, _)| prefix_drops(&entries));
        let digests = paths
            .and_then(|paths| reasoning::confirmed_drops(chat, &paths))
            .filter(|d| !d.is_empty());
        let mode = match digests {
            Some(_) => BindingMode::Strict,
            None => BindingMode::DropBlock,
        };
        if prefix.binding != mode {
            if digests.is_none() {
                warn!(
                    agent_id = id,
                    "No verifiable Anthropic prefix drops; still sending drop_block"
                );
            }
            prefix.binding = mode;
            if let Err(error) = db::set_prefix_binding(pool, prefix.epoch, mode).await {
                warn!(agent_id = id, %error, "Binding mode kept for this turn only");
            }
        }
        if let Some(digests) = digests {
            exclude(pool, id, &digests, transcript).await;
        }
    }
}

/// Makes the reasoning from before bindings that `destination` just answered
/// its own, for every agent that reads those rows.
pub(super) async fn adopt(
    pool: &db::SqlitePool,
    id: &str,
    model: &str,
    destination: &Destination,
    transcript: &mut Transcript,
) {
    let protocol = reasoning::protocol(destination.provider, model);
    let Some(binding) = destination.binding.as_deref() else {
        return;
    };
    if !transcript
        .iter()
        .any(|row| reasoning::has_unbound(row, &protocol))
    {
        return;
    }
    if let Err(error) = db::adopt_reasoning(pool, id, &protocol, binding).await {
        warn!(agent_id = id, %error, "Old reasoning adopted for this turn only");
    }
    let adopt = |row: &mut _| reasoning::adopt(row, &protocol, binding);
    transcript
        .edit(|rows| rows.iter_mut().for_each(adopt))
        .await;
}

/// Stops replaying the reasoning and item ids in `digests`.
pub(super) async fn exclude(
    pool: &db::SqlitePool,
    id: &str,
    digests: &BTreeSet<String>,
    transcript: &mut Transcript,
) {
    // The provider's answer must survive a failed local write.
    match db::record_thinking_drops(pool, id, digests).await {
        Ok(new) => info!(
            agent_id = id,
            new,
            repeated = digests.len() - new,
            "Unusable provider state excluded"
        ),
        Err(_) => warn!(
            agent_id = id,
            count = digests.len(),
            "Could not persist exclusions; filtered this turn only"
        ),
    }
    transcript
        .edit(|messages| reasoning::exclude_thinking(messages, digests))
        .await;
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

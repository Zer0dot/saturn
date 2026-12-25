//! A turn's working transcript with each message's request cost measured
//! once, when it enters; every edit keeps the per-message costs in step.

use super::ingress::{self, Archive, RequestTools};
use super::RequestAccounting;
use crate::provider_keys::ProviderName;
use genai::chat::{ChatMessage, ChatRole, ContentPart};
use std::sync::Arc;

/// What one message adds to a provider request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Cost {
    pub tokens: usize,
    /// Serialized size of the non-binary parts.
    pub bytes: usize,
    /// Serialized size of the options, which requests rewrite.
    pub options: usize,
    /// Longest JSON-escaped text `bound_request` may shrink; 0 when exempt.
    pub widest: usize,
    /// Carries a native tool call or response.
    pub native: bool,
}

impl Cost {
    pub(crate) fn of(message: &ChatMessage) -> Self {
        let mut cost = Self {
            tokens: super::message_tokens(message),
            ..Self::sized(message)
        };
        if message.role != ChatRole::System && !crate::reasoning::has_private_state(message) {
            let parts = message.content.parts().iter();
            cost.widest = parts
                .map(|part| match part {
                    ContentPart::Text(text) | ContentPart::ReasoningContent(text) => json_len(text),
                    ContentPart::ToolResponse(response) => json_len(&response.content),
                    ContentPart::ToolCall(call) => json_len(&call.fn_arguments.to_string()),
                    _ => 0,
                })
                .max()
                .unwrap_or(0);
        }
        cost
    }

    /// The request bytes and shape alone; never tokenizes, so `tokens` is 0.
    pub(crate) fn sized(message: &ChatMessage) -> Self {
        let mut cost = Self {
            options: json_len(&message.options),
            ..Self::default()
        };
        for part in message.content.parts() {
            cost.native |= matches!(
                part,
                ContentPart::ToolCall(_) | ContentPart::ToolResponse(_)
            );
            if !matches!(part, ContentPart::Binary(_)) {
                cost.bytes = cost.bytes.saturating_add(json_len(part));
            }
        }
        cost
    }
}

/// Serialized size; a value that cannot serialize never fits.
fn json_len(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |json| json.len())
}

/// The provider and destination binding that decide what replay keeps.
pub(crate) type ReplayKey = (Option<ProviderName>, Option<String>);

/// What one message costs as replayed for the current [`ReplayKey`].
#[derive(Clone, Copy)]
enum Replayed {
    Unmeasured,
    Dropped,
    Kept(Cost),
}

#[derive(Default)]
pub(crate) struct Transcript {
    messages: Arc<Vec<ChatMessage>>,
    costs: Vec<Cost>,
    replayed: Vec<Replayed>,
    replay_key: ReplayKey,
}

impl std::ops::Deref for Transcript {
    type Target = [ChatMessage];

    fn deref(&self) -> &[ChatMessage] {
        &self.messages
    }
}

impl Extend<ChatMessage> for Transcript {
    fn extend<I: IntoIterator<Item = ChatMessage>>(&mut self, messages: I) {
        messages.into_iter().for_each(|message| self.push(message));
    }
}

impl Transcript {
    pub(crate) async fn new(messages: Vec<ChatMessage>) -> Self {
        let mut transcript = Self {
            messages: Arc::new(messages),
            ..Self::default()
        };
        transcript.edit(|_| {}).await;
        transcript
    }

    /// The messages as they stand, shared without copying.
    pub(crate) fn shared(&self) -> Arc<Vec<ChatMessage>> {
        self.messages.clone()
    }

    /// Request totals of the transcript as it stands plus `tools`.
    pub(crate) fn tally(&self, tools: &RequestTools) -> RequestAccounting {
        ingress::tally(self.costs.iter().copied(), tools)
    }

    pub(crate) fn push(&mut self, message: ChatMessage) {
        self.costs.push(Cost::of(&message));
        self.replayed.push(Replayed::Unmeasured);
        Arc::make_mut(&mut self.messages).push(message);
    }

    /// Replaces one message; `cost` must be `Cost::of(&message)`.
    pub(crate) fn set(&mut self, index: usize, message: ChatMessage, cost: Cost) {
        debug_assert_eq!(cost, Cost::of(&message), "stale cost for message {index}");
        self.costs[index] = cost;
        self.replayed[index] = Replayed::Unmeasured;
        Arc::make_mut(&mut self.messages)[index] = message;
    }

    /// Applies an arbitrary edit, then measures every message again off the
    /// async workers.
    pub(crate) async fn edit<R>(&mut self, edit: impl FnOnce(&mut Vec<ChatMessage>) -> R) -> R {
        let result = edit(Arc::make_mut(&mut self.messages));
        let costs = |messages: &[ChatMessage]| messages.iter().map(Cost::of).collect();
        self.costs = super::measured(&self.messages, costs).await;
        self.replayed = vec![Replayed::Unmeasured; self.costs.len()];
        result
    }

    /// `ingress::bound_request`'s first pass over `[from..]`, measuring only
    /// the messages it shrinks. `false`, with nothing changed, when that pass
    /// alone would not settle the request.
    fn bound_oversized(
        &mut self,
        from: usize,
        tools: &RequestTools,
        input_budget: usize,
        archive: Archive<'_>,
    ) -> bool {
        let entries = self.messages[from..].iter().zip(&self.costs[from..]);
        let standing = entries
            .clone()
            .filter(|(message, _)| message.role == ChatRole::System)
            .map(|(_, cost)| *cost);
        if ingress::check_costs(standing, tools, input_budget).is_err() {
            return false;
        }
        let limit = ingress::part_limit(input_budget);
        let mut costs = Vec::with_capacity(entries.len());
        let mut bounded = Vec::new();
        for (index, (message, cost)) in (from..).zip(entries) {
            let mut cost = *cost;
            if cost.widest > limit {
                let mut message = message.clone();
                if ingress::bound_parts(&mut message, input_budget, Some(archive)).is_err() {
                    return false;
                }
                cost = Cost::of(&message);
                bounded.push((index, message, cost));
            }
            costs.push(cost);
        }
        if ingress::check_bytes(ingress::tally(costs, tools).bytes, input_budget).is_err() {
            return false;
        }
        for (index, message, cost) in bounded {
            self.set(index, message, cost);
        }
        true
    }

    /// `ingress::bound_messages` over the history after the standing prompt.
    pub(crate) async fn bound_history(
        &mut self,
        input_budget: usize,
        archive: Archive<'_>,
    ) -> std::io::Result<bool> {
        if self.bound_oversized(1, &RequestTools::NONE, input_budget, archive) {
            return Ok(false);
        }
        self.edit(|messages| {
            let mut history = messages.split_off(1);
            let projected = ingress::bound_messages(&mut history, input_budget, Some(archive));
            messages.extend(history);
            projected
        })
        .await
    }

    /// `ingress::bound_request` over the whole transcript.
    pub(crate) async fn bound(
        &mut self,
        tools: &RequestTools,
        input_budget: usize,
        archive: Archive<'_>,
    ) -> std::io::Result<()> {
        if self.bound_oversized(0, tools, input_budget, archive) {
            return Ok(());
        }
        self.edit(|messages| ingress::bound_request(messages, tools, input_budget, Some(archive)))
            .await
    }

    /// `ingress::check_request_accounting` of `request`, which was built from
    /// this transcript by mapping each message through `replay` for `key`,
    /// appending the continuation turn and merging adjacent user turns. Only
    /// merged and appended messages are measured here; a request built any
    /// other way is recounted in full.
    pub(crate) fn check_request(
        &mut self,
        request: &[ChatMessage],
        key: ReplayKey,
        replay: impl Fn(ChatMessage) -> Option<ChatMessage>,
        tools: &RequestTools,
        input_budget: usize,
    ) -> std::io::Result<RequestAccounting> {
        if self.replay_key != key {
            self.replayed.fill(Replayed::Unmeasured);
            self.replay_key = key;
        }
        let entries = self.messages.iter().zip(&self.costs);
        for ((message, cost), replayed) in entries.zip(&mut self.replayed) {
            if !matches!(replayed, Replayed::Unmeasured) {
                continue;
            }
            let Some(out) = replay(message.clone()) else {
                *replayed = Replayed::Dropped;
                continue;
            };
            *replayed = match (serde_json::to_vec(&out), serde_json::to_vec(message)) {
                (Ok(out), Ok(message)) if out == message => Replayed::Kept(*cost),
                _ => Replayed::Kept(Cost::of(&out)),
            };
        }
        let costs = self.request_costs(request);
        debug_assert!(costs.is_some(), "request does not follow the transcript");
        match costs {
            Some(costs) => ingress::check_costs(costs, tools, input_budget),
            None => ingress::check_request_accounting(request, tools, input_budget),
        }
    }

    /// Each request message's cost, its source's with the request's options
    /// while it arrived unmerged; `None` when `request` does not follow the
    /// replayed transcript.
    fn request_costs(&self, request: &[ChatMessage]) -> Option<Vec<Cost>> {
        let entries = self.messages.iter().zip(&self.replayed);
        let mut sources = entries
            .filter_map(|(message, replayed)| match replayed {
                Replayed::Kept(cost) => Some((&message.role, *cost)),
                Replayed::Unmeasured | Replayed::Dropped => None,
            })
            .peekable();
        let next_user = |(role, _): &(&ChatRole, Cost)| **role == ChatRole::User;
        let mut costs = Vec::with_capacity(request.len());
        for (index, message) in request.iter().enumerate() {
            let user = message.role == ChatRole::User;
            let cost = match sources.next() {
                Some((role, cost)) if *role == message.role => {
                    let mut merged = false;
                    while user && sources.next_if(next_user).is_some() {
                        merged = true;
                    }
                    if merged {
                        Cost::of(message)
                    } else {
                        Cost {
                            options: json_len(&message.options),
                            ..cost
                        }
                    }
                }
                None if user && index + 1 == request.len() => Cost::of(message),
                _ => return None,
            };
            costs.push(cost);
        }
        sources.next().is_none().then_some(costs)
    }
}

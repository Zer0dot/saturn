//! The only place that keeps denied invocation arguments, owned by one turn.

use crate::approval::{self, Decision, DecisionSource};
use crate::db::{Agent, MessageSender};
use crate::tools::agent_fs::{ApprovedTarget, WritePin};
use crate::tools::{self, ToolContext};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

use super::setup::BatchItem;

pub(super) const TOOL: &str = "request_tool_approval";
const TTL: Duration = Duration::from_secs(180);
const MAX_HELD: usize = 8;
const MAX_OPENED: usize = 8;
const MAX_ARGUMENT_BYTES: usize = 256 * 1024;

pub(super) fn turn_user<'a>(agent: &Agent, batch: &'a [BatchItem]) -> Option<&'a str> {
    if agent.ephemeral_parent_id.is_some() || agent.is_skill_scout {
        return None;
    }
    unique_user(batch.iter().map(|item| &item.message.sender))
}

fn unique_user<'a>(mut senders: impl Iterator<Item = &'a MessageSender>) -> Option<&'a str> {
    let first = senders.next()?;
    let MessageSender::User(id) = first else {
        return None;
    };
    senders.all(|sender| sender == first).then_some(id)
}

pub(super) struct DeniedWrite {
    pub name: &'static str,
    pub args: Value,
    pub pin: WritePin,
    pub authorization: Option<crate::authorization::Snapshot>,
    preview: String,
    fingerprint: [u8; 32],
}

impl DeniedWrite {
    // Only direct writes with an inspectable target can be pinned through the
    // actual open. Shells, launchers, integrations and credential reads are not
    // migrated: identical JSON does not bind their execution target.
    pub(super) async fn capture(ctx: &ToolContext<'_>, name: &str, args: &Value) -> Option<Self> {
        let repaired = tools::dispatch::repair_stringified_args(args);
        let args = repaired.as_ref().unwrap_or(args);
        let string = |key| args.get(key).and_then(Value::as_str);
        let (name, edit, bytes) = match name {
            "edit_file" if args.get("edits").is_some() => {
                let edits = tools::edit_file::batch(args).ok()?;
                (
                    "edit_file",
                    true,
                    edits.iter().map(|edit| edit.new_string.len()).sum(),
                )
            }
            "edit_file" => {
                string("old_string")?;
                ("edit_file", true, string("new_string")?.len())
            }
            "write_file" => ("write_file", false, string("content")?.len()),
            _ => return None,
        };
        let has_hash = string("expected_hash").is_some_and(|hash| {
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        });
        let path = string("path")?;
        let mut canonical_args = args.clone();
        canonical_args.sort_all_objects();
        let encoded = serde_json::to_vec(&canonical_args).ok()?;
        if encoded.len() > MAX_ARGUMENT_BYTES {
            return None;
        }
        let pin = WritePin::capture(ctx, path).await?;
        if (!pin.is_new() && !has_hash)
            || (pin.is_new() && (edit || args.get("expected_hash").is_some()))
        {
            return None;
        }
        let display = pin.path().to_str()?;
        if display.len() > 560
            || display.chars().any(|c| {
                c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        {
            return None;
        }
        let display = approval::redact::text(display);
        let verb = match (edit, pin.is_new()) {
            (true, _) => "Edit",
            (_, true) => "Create",
            _ => "Replace",
        };
        let preview = format!("{verb} {display} ({bytes} bytes of new content; content hidden)");
        let mut digest = Sha256::new();
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(encoded);
        Some(Self {
            name,
            args: args.clone(),
            pin,
            authorization: None,
            preview,
            fingerprint: digest.finalize().into(),
        })
    }

    pub(super) fn preview(&self) -> &str {
        &self.preview
    }

    pub(super) async fn target_is_current(&self, ctx: &ToolContext<'_>) -> bool {
        let Some(raw) = self.args.get("path").and_then(Value::as_str) else {
            return false;
        };
        WritePin::capture(ctx, raw).await.as_ref() == Some(&self.pin)
    }
}

struct Held<T> {
    id: Uuid,
    expires: Instant,
    fingerprint: [u8; 32],
    value: T,
}

struct Denials<T> {
    // The last blocked ID moves even when the new denial is hard or unsupported.
    latest: Option<Uuid>,
    pending: VecDeque<Held<T>>,
    opened: HashSet<[u8; 32]>,
}

impl<T> Default for Denials<T> {
    fn default() -> Self {
        Self {
            latest: None,
            pending: VecDeque::new(),
            opened: HashSet::new(),
        }
    }
}

impl<T> Denials<T> {
    fn record(&mut self, candidate: Option<(T, [u8; 32])>, now: Instant) -> Option<Uuid> {
        let id = Uuid::new_v4();
        self.latest = Some(id);
        let (value, fingerprint) = candidate?;
        if self.opened.contains(&fingerprint) || self.opened.len() >= MAX_OPENED {
            return None;
        }
        self.pending.retain(|held| now < held.expires);
        if self.pending.len() == MAX_HELD {
            self.pending.pop_front();
        }
        self.pending.push_back(Held {
            id,
            expires: now + TTL,
            fingerprint,
            value,
        });
        Some(id)
    }

    fn take(&mut self, selector: &str, now: Instant) -> Result<(Uuid, T, Instant), &'static str> {
        let id = if selector == "latest" {
            self.latest
        } else {
            Uuid::parse_str(selector).ok()
        };
        let index = self
            .pending
            .iter()
            .position(|held| Some(held.id) == id)
            .ok_or("That blocked call is unavailable for approval in this turn")?;
        let held = self.pending.remove(index).expect("found entry");
        if now >= held.expires
            || self.opened.len() >= MAX_OPENED
            || !self.opened.insert(held.fingerprint)
        {
            return Err("That blocked call expired or was already requested");
        }
        Ok((held.id, held.value, held.expires))
    }
}

#[derive(Default)]
pub(super) struct BlockedWrites(Denials<DeniedWrite>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<'a> {
    blocked_call_id: &'a str,
}

impl BlockedWrites {
    pub(super) fn blocked(
        &mut self,
        decision: Decision,
        scope: approval::CallScope,
        candidate: Option<DeniedWrite>,
    ) -> String {
        let candidate = candidate.filter(|call| {
            matches!(
                decision,
                Decision::Block {
                    source: DecisionSource::Classifier,
                    ..
                }
            ) && !scope.restriction_only && matches!(&scope.file, Some(ApprovedTarget::Exact(path)) if path == call.pin.path())
        });
        let migrated = candidate.is_some();
        let id = self.0.record(
            candidate.map(|mut call| {
                call.authorization = scope.authorization;
                let fp = call.fingerprint;
                (call, fp)
            }),
            Instant::now(),
        );
        let Decision::Block { reason, .. } = &decision else {
            unreachable!("record only blocks");
        };
        match id {
            Some(id) => format!("Blocked by auto mode: {reason}. Choose another approach or call request_tool_approval with blocked_call_id {id} (or latest) for this exact call."),
            None if migrated => format!("Blocked by auto mode: {reason}. A new approval request is unavailable for this call; choose another approach."),
            None => decision.blocked_message().expect("record only blocks"),
        }
    }

    pub(super) fn claim(
        &mut self,
        args: &Value,
    ) -> Result<(Uuid, DeniedWrite, Instant), &'static str> {
        let repaired = tools::dispatch::repair_stringified_args(args);
        let request = Request::deserialize(repaired.as_ref().unwrap_or(args))
            .map_err(|_| "Pass only blocked_call_id (a full ID or latest)")?;
        self.0.take(request.blocked_call_id, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_never_falls_back_past_hard_or_decided_or_expired() {
        let now = Instant::now();
        let mut calls = Denials::default();
        let first = calls.record(Some(("first", [1; 32])), now).unwrap();
        calls.record(None, now);
        assert!(calls.take("latest", now).is_err());
        let second = calls.record(Some(("second", [2; 32])), now).unwrap();
        assert_eq!(calls.take("latest", now).unwrap().0, second);
        assert!(calls.take("latest", now).is_err());
        let third_time = now + Duration::from_secs(1);
        let third = calls.record(Some(("third", [3; 32])), third_time).unwrap();
        assert!(calls.take("latest", third_time + TTL).is_err());
        assert!(calls.take(&third.to_string(), third_time + TTL).is_err());
        assert_eq!(calls.take(&first.to_string(), now).unwrap().1, "first");
    }

    #[test]
    fn repeated_denials_use_the_newest_exact_call_but_open_only_once() {
        let now = Instant::now();
        let mut calls = Denials::default();
        let first = calls.record(Some(("original", [1; 32])), now).unwrap();
        let later = now + Duration::from_secs(1);
        let second = calls.record(Some(("changed", [1; 32])), later).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            calls.take("latest", later).unwrap(),
            (second, "changed", later + TTL)
        );
        assert!(calls.take(&first.to_string(), later).is_err());
        assert!(calls.record(Some(("changed", [1; 32])), later).is_none());
        assert!(calls.take("latest", later).is_err());
    }

    #[test]
    fn ambiguous_origin_never_selects_a_human() {
        let alice = MessageSender::User("a".into());
        let bob = MessageSender::User("b".into());
        let agent = MessageSender::Agent("a".into());
        assert_eq!(unique_user([&alice, &alice].into_iter()), Some("a"));
        assert_eq!(unique_user([&alice, &bob].into_iter()), None);
        assert_eq!(unique_user([&agent, &alice].into_iter()), None);
        assert_eq!(unique_user([&MessageSender::System].into_iter()), None);
    }
}

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOrigin {
    #[default]
    Unknown,
    User,
    Agent,
    Runtime,
    Schedule,
    Watcher,
    Webhook,
    Compaction,
    ToolRoundLimit,
}

impl HistoryOrigin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::User => "user",
            Self::Agent => "agent",
            Self::Runtime => "runtime",
            Self::Schedule => "schedule",
            Self::Watcher => "watcher",
            Self::Webhook => "webhook",
            Self::Compaction => "compaction",
            Self::ToolRoundLimit => "tool_round_limit",
        }
    }

    pub(crate) fn persisted(
        value: Option<&str>,
        label: Option<&str>,
        message_id: Option<&str>,
        entry: &Value,
    ) -> Self {
        if let Some(origin) =
            value.and_then(|value| serde_json::from_value(Value::String(value.into())).ok())
        {
            return origin;
        }
        // Compatibility for runtime-generated pre-027 summaries, not arbitrary
        // message prose. Never override explicit metadata or linked deliveries.
        if value.is_none()
            && label == Some("system")
            && message_id.is_none()
            && legacy_compaction(entry)
        {
            return Self::Compaction;
        }
        Self::from_label(label)
    }

    pub(crate) fn from_label(label: Option<&str>) -> Self {
        match label {
            Some("system") => Self::Runtime,
            Some("self" | "self:delivered") => Self::Agent,
            Some(label) if label == "user" || label.starts_with("user:") => Self::User,
            Some(label) if label.contains(':') => Self::Agent,
            _ => Self::Unknown,
        }
    }

    pub(crate) fn delivered(sender_kind: &str, payload: &str) -> Self {
        match sender_kind {
            "user" => Self::User,
            "agent" => Self::Agent,
            "system" => {
                if payload.starts_with("[trigger:schedule:") {
                    Self::Schedule
                } else if payload.starts_with("[trigger:watcher:") {
                    Self::Watcher
                } else if payload.starts_with("[trigger:webhook:") {
                    Self::Webhook
                } else {
                    Self::Runtime
                }
            }
            _ => Self::Unknown,
        }
    }
}

fn legacy_compaction(entry: &Value) -> bool {
    let Some(parts) = entry.get("content").and_then(Value::as_array) else {
        return false;
    };
    if parts.len() != 1 {
        return false;
    }
    let Some(text) = parts[0].get("Text").and_then(Value::as_str) else {
        return false;
    };
    let role = entry.get("role").and_then(Value::as_str);
    if role == Some("User")
        && text.starts_with("[COMPACTED HISTORY - recent working history retained]\n")
    {
        return true;
    }
    if role != Some("Assistant") {
        return false;
    }
    if let Some(rest) = text.strip_prefix("[COMPACTED HISTORY - ") {
        if let Some((tokens, _)) = rest.split_once(" tokens compressed to summary]\n\n") {
            return !tokens.is_empty() && tokens.bytes().all(|ch| ch.is_ascii_digit());
        }
    }
    text.strip_prefix("[TRUNCATED HISTORY - ")
        .and_then(|rest| rest.strip_suffix(" oldest messages dropped to fit the context window]"))
        .is_some_and(|count| !count.is_empty() && count.bytes().all(|ch| ch.is_ascii_digit()))
}

pub(crate) fn integration_ids(entry: &Value) -> Vec<String> {
    if entry.get("role").and_then(Value::as_str) != Some("Tool") {
        return Vec::new();
    }
    entry
        .get("integration_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn set_integration_ids(entry: &mut Value, ids: &[String]) {
    let is_tool = entry.get("role").and_then(Value::as_str) == Some("Tool");
    if let Some(object) = entry.as_object_mut() {
        if is_tool && !ids.is_empty() {
            object.insert("integration_ids".into(), serde_json::json!(ids));
        } else {
            object.remove("integration_ids");
        }
    }
}

/// Removes signatures, custom blocks and call mirrors from a history entry.
fn drop_private_state(entry: &mut Value) {
    let Some(parts) = entry.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    parts.retain(|part| part.get("ThoughtSignature").is_none() && part.get("Custom").is_none());
    for part in parts {
        if let Some(call) = part.get_mut("ToolCall").and_then(Value::as_object_mut) {
            call.remove("thought_signatures");
        }
    }
}

pub(crate) fn stamp(entry: &mut Value, from: Option<&str>, row: &crate::db::AppendedHistoryRow) {
    drop_private_state(entry);
    if let Some(object) = entry.as_object_mut() {
        object.insert("created_at".into(), row.created_at.into());
        object.insert("seq".into(), row.seq.into());
        object.insert("origin".into(), row.origin.as_str().into());
        if let Some(from) = from {
            object.insert("from".into(), from.into());
        }
        if let Some(kind) = &row.msg_type {
            object.insert("msg_type".into(), kind.clone().into());
        }
        if let Some(id) = &row.message_id {
            object.insert("message_id".into(), id.clone().into());
        }
        crate::tools::task_metadata::project(entry, &row.task_labels);
        set_integration_ids(entry, &row.integration_ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entries_carry_no_private_reasoning_state() {
        let call = |signed: bool| {
            let mut call = json!({"call_id":"c", "fn_name":"bash", "fn_arguments":{}});
            if signed {
                call["thought_signatures"] = json!(["opaque"]);
            }
            json!({ "ToolCall": call })
        };
        let custom = |kind: &str| json!({"Custom":{"model_iden":null, "data":{"type":kind}}});
        let mut entry = json!({"role":"Assistant", "content":[{"ThoughtSignature":"opaque"},
            {"ReasoningContent":"readable"}, custom("redacted_thinking"), {"Text":"answer"},
            call(true), custom("saturn_reasoning_provenance")]});
        drop_private_state(&mut entry);
        let public = json!([{"ReasoningContent":"readable"}, {"Text":"answer"}, call(false)]);
        assert_eq!(entry["content"], public);
        let mut plain = json!({"role":"User", "content":"ThoughtSignature"});
        drop_private_state(&mut plain);
        assert_eq!(plain["content"], "ThoughtSignature");
    }

    #[test]
    fn only_system_delivery_can_identify_a_trigger() {
        for (prefix, origin) in [
            ("schedule", HistoryOrigin::Schedule),
            ("watcher", HistoryOrigin::Watcher),
            ("webhook", HistoryOrigin::Webhook),
        ] {
            let payload = format!("[trigger:{prefix}:fixture]\npayload");
            assert_eq!(HistoryOrigin::delivered("system", &payload), origin);
            assert_eq!(
                HistoryOrigin::delivered("user", &payload),
                HistoryOrigin::User
            );
            assert_eq!(
                HistoryOrigin::delivered("agent", &payload),
                HistoryOrigin::Agent
            );
        }
        assert_eq!(HistoryOrigin::from_label(None), HistoryOrigin::Unknown);
        assert_eq!(
            HistoryOrigin::from_label(Some("user:u:SYSTEM")),
            HistoryOrigin::User
        );
    }
}

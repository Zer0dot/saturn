use crate::prefix::media::is_pdf;
use crate::tools::agent_fs::store_upload;
use crate::tools::{task_metadata, tool_package};
use base64::Engine as _;
use genai::chat::{Binary, BinarySource};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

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

/// Whether a row's own agent or Saturn wrote it, so that it awaits no answer.
pub(crate) fn is_settled(from_label: Option<&str>) -> bool {
    matches!(from_label, Some("self" | "self:delivered" | "system"))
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
            object.insert("integration_ids".into(), json!(ids));
        } else {
            object.remove("integration_ids");
        }
    }
}

/// Shows a call that `use_tool` only passes on as the call it makes.
fn show_own_calls(entry: &mut Value) {
    let parts = entry.get_mut("content").and_then(Value::as_array_mut);
    for part in parts.into_iter().flatten() {
        let Some(call) = part.get_mut("ToolCall").and_then(Value::as_object_mut) else {
            continue;
        };
        let (Some(tool), Some(args)) = (call.get("fn_name"), call.get("fn_arguments")) else {
            continue;
        };
        let own = tool_package::passed_on(tool.as_str().unwrap_or_default(), args);
        if let Some((name, args)) = own {
            let (name, args) = (json!(name), task_metadata::arguments(args, false));
            call.insert("fn_name".into(), name);
            call.insert("fn_arguments".into(), args);
        }
    }
}

/// Holds what the readers of a row see, where its content for the model is a
/// shorter or converted form of that.
pub(crate) const SHOWN: &str = "shown";

/// Takes from a row what its readers see in place of its content.
pub(crate) fn take_shown(entry: &mut Value) -> Option<Value> {
    entry.as_object_mut()?.remove(SHOWN)
}

pub(crate) fn set_shown(entry: &mut Value, shown: Option<Value>) {
    if let (Some(object), Some(shown)) = (entry.as_object_mut(), shown) {
        object.insert(SHOWN.into(), shown);
    }
}

/// What the readers of the row `entry` see as its content.
pub(crate) fn seen(entry: &Value) -> Value {
    if let Some(shown) = entry.get(SHOWN) {
        return shown.clone();
    }
    let mut seen = json!({"content": entry.get("content")});
    drop_private_state(&mut seen);
    crate::prefix::media::show_by_name(&mut seen);
    seen["content"].take()
}

/// Gives `now`, stored in the place of the row `was`, the keys of that row that
/// a message has not. Its readers see what they saw.
pub(crate) fn carry(was: &Value, now: &mut Value) {
    task_metadata::project(now, &task_metadata::preserved_labels(was));
    set_integration_ids(now, &integration_ids(was));
    let before = seen(was);
    // A compaction makes tool rows into records, which readers get as such.
    if was["role"] == now["role"] && before != seen(now) {
        set_shown(now, Some(before));
    }
}

/// Stores the files that `entry` embeds as uploads and names those in their
/// place. A file that cannot be stored stays as it is.
pub(crate) fn deliver_files(
    entry: &mut Value,
    uploads_dir: &str,
    max_bytes: usize,
) -> std::io::Result<()> {
    let parts = match entry.get_mut("content") {
        Some(Value::Array(parts)) => parts.as_mut_slice(),
        Some(part) => std::slice::from_mut(part),
        None => return Ok(()),
    };
    let (mut delivered, mut failed) = (false, Ok(()));
    for part in parts {
        match project_part(part, uploads_dir, max_bytes) {
            Ok(projected) => delivered |= projected,
            Err(error) => failed = Err(error),
        }
    }
    if delivered && entry.get("from").and_then(Value::as_str) == Some("self") {
        entry["from"] = json!("self:delivered");
    }
    failed
}

fn project_part(part: &mut Value, uploads_dir: &str, max_bytes: usize) -> std::io::Result<bool> {
    let binary = part.as_object().and_then(|object| {
        object
            .get("Binary")
            .or_else(|| object.get("binary"))
            .and_then(|raw| serde_json::from_value::<Binary>(raw.clone()).ok())
    });
    let Some(binary) = binary else {
        return Ok(false);
    };
    let Some((filename, mime)) = materialize_binary(&binary, uploads_dir, max_bytes)? else {
        return Ok(false);
    };
    *part = json!({"Text": format!("[File: {filename} ({mime})]")});
    Ok(true)
}

fn materialize_binary(
    binary: &Binary,
    uploads_dir: &str,
    max_bytes: usize,
) -> std::io::Result<Option<(String, String)>> {
    let BinarySource::Base64(encoded) = &binary.source else {
        return Ok(None);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.as_bytes()) else {
        return Ok(None);
    };
    if bytes.len() > max_bytes {
        return Ok(None);
    }

    let (mime, extension) = if is_pdf(&bytes) {
        ("application/pdf", "pdf")
    } else {
        // The files endpoint derives Content-Type from the extension. Do not
        // let a legacy/provider-supplied name mint active same-origin HTML,
        // SVG, or another executable type. Unknown bytes remain downloadable.
        ("application/octet-stream", "bin")
    };
    // The caller entered the worker view before any filesystem operation.
    // Storage uses pinned regular inodes, not check-then-reopen paths.
    let filename = store_upload(Path::new(uploads_dir), &bytes, extension)?;
    Ok(Some((filename, mime.to_string())))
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
    if let Some(shown) = &row.shown {
        entry["content"] = shown.clone();
    }
    drop_private_state(entry);
    show_own_calls(entry);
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
        task_metadata::project(entry, &row.task_labels);
        set_integration_ids(entry, &row.integration_ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_call_through_use_tool_shows_the_tool_it_calls() {
        let input = json!({"text":"hi"});
        let package = json!({"name":"ping", "arguments":input});
        let asks = json!({"name":"tool:ping"});
        for (given, shown) in [
            (
                json!({"name":"tool:ping", "arguments":input}),
                ("ping", &input),
            ),
            (
                json!({"name":"tool:ping", "arguments":input.to_string()}),
                ("ping", &input),
            ),
            // It runs nothing without arguments.
            (asks.clone(), ("use_tool", &asks)),
            (package.clone(), ("use_tool", &package)),
        ] {
            let call = json!({"call_id":"c", "fn_name":"use_tool", "fn_arguments":given});
            let mut entry = json!({"role":"Assistant", "content":[{"ToolCall":call}]});
            stamp(&mut entry, Some("self"), &Default::default());
            let call = &entry["content"][0]["ToolCall"];
            let (name, args) = (call["fn_name"].as_str().unwrap(), &call["fn_arguments"]);
            assert_eq!((name, args), shown);
        }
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

    fn encoded(content_type: &str, bytes: &[u8], name: &str) -> Binary {
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        Binary::from_base64(content_type, data, Some(name.to_string()))
    }

    #[test]
    fn projection_rejects_oversize_and_url_sources() {
        let temp = tempfile::tempdir().unwrap();
        let base64_binary = encoded("application/octet-stream", b"too large", "file.bin");
        let url_binary = Binary::from_url(
            "application/pdf",
            "https://example.invalid/private.pdf",
            Some("private.pdf".to_string()),
        );
        assert!(
            materialize_binary(&base64_binary, temp.path().to_str().unwrap(), 1)
                .unwrap()
                .is_none()
        );
        assert!(
            materialize_binary(&url_binary, temp.path().to_str().unwrap(), 1024)
                .unwrap()
                .is_none()
        );
        assert!(temp.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn unverified_types_cannot_create_active_downloads() {
        let temp = tempfile::tempdir().unwrap();
        for (content_type, name) in [
            ("application/pdf", "fake.pdf"),
            ("text/html", "active.html"),
            ("image/svg+xml", "active.svg"),
        ] {
            let binary = encoded(content_type, b"not verified media", name);
            let (filename, mime) = materialize_binary(&binary, temp.path().to_str().unwrap(), 1024)
                .unwrap()
                .unwrap();
            assert!(filename.ends_with(".bin"), "{filename}");
            assert_eq!(mime, "application/octet-stream");
        }
    }
}

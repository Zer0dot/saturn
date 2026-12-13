//! Pair each response at most once before folding adjacent tools for display.
use std::collections::HashMap;

use saturn_app_client::surfaces::conversation::ScenePublication;
use serde_json::Value;

use super::{
    comm_batch_header, comm_label, get_text, is_comm_tool, iter_parts, DisplayItem, ToolBatchItem,
};
use crate::models::{GraphState, HistoryEntry};

fn call_id(part: &Value) -> Option<&str> {
    part.get("call_id")?.as_str().filter(|id| !id.is_empty())
}

fn pair_responses<'a>(
    calls: &[&Value],
    responses: &mut [Option<&'a Value>],
) -> Vec<Option<&'a Value>> {
    let mut positions: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, response) in responses.iter().copied().enumerate().rev() {
        if let Some(id) = response.and_then(call_id) {
            positions.entry(id).or_default().push(idx);
        }
    }
    let mut matched = vec![None; calls.len()];
    for (idx, call) in calls.iter().enumerate() {
        if let Some(pos) = call_id(call)
            .and_then(|id| positions.get_mut(id))
            .and_then(Vec::pop)
        {
            matched[idx] = responses[pos].take();
        }
    }
    // Only legacy parts without IDs may fall back to position. Reserve exact
    // matches first so a missing or reordered result cannot be shown twice.
    for (idx, response) in responses.iter_mut().take(calls.len()).enumerate() {
        if matched[idx].is_none()
            && (call_id(calls[idx]).is_none() || response.and_then(call_id).is_none())
        {
            matched[idx] = response.take();
        }
    }
    matched
}

// Avoid copying every sibling's arguments and results for each split part.
fn with_content(row: &HistoryEntry, content: Value) -> HistoryEntry {
    HistoryEntry {
        content,
        role: row.role.clone(),
        from: row.from.clone(),
        seq: row.seq,
        origin: row.origin,
        msg_type: row.msg_type,
        message_id: row.message_id.clone(),
        integration_ids: row.integration_ids.clone(),
        created_at: row.created_at,
    }
}

pub(super) fn append_tools(
    items: &mut Vec<DisplayItem>,
    row: &HistoryEntry,
    next: Option<&HistoryEntry>,
    index: usize,
    graph: &GraphState,
) {
    let assistant = row.role == "Assistant";
    let result = if assistant { next } else { Some(row) };
    let mut responses: Vec<_> = result
        .into_iter()
        .flat_map(|r| iter_parts(&r.content, "ToolResponse", "tool_response"))
        .map(Some)
        .collect();
    if assistant {
        if let Some(content) = extract_text_parts(&row.content) {
            items.push(DisplayItem::AssistantMsg(with_content(row, content)));
        }
        let calls: Vec<_> = iter_parts(&row.content, "ToolCall", "tool_call").collect();
        let matched = pair_responses(&calls, &mut responses);
        for (idx, (call, response)) in calls.into_iter().zip(matched).enumerate() {
            let ts = row.created_at as i64;
            let id = call_id(call)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("ts{ts}-{index}-{idx}"));
            let name =
                tool_name_from_fields(call, CALL_NAME_FIELDS).unwrap_or_else(|| "tool".into());
            if name == "publish_scene" {
                // Do not put the scene source into expandable call details.
                if let Some((row, response)) = result.zip(response) {
                    append_result(items, row, response, &id, name, graph);
                }
                continue;
            }
            let content = wrap_single_part("ToolCall", call);
            items.push(DisplayItem::ToolUse {
                key: format!("tool-{id}-{ts}"),
                comm: comm_label(&name, Some(&content), graph),
                tool_name: name,
                call_entry: Some(with_content(row, content)),
                result_entry: result.zip(response).map(|(r, part)| {
                    Box::new(with_content(r, wrap_single_part("ToolResponse", part)))
                }),
            });
        }
    }
    let Some(result) = result else { return };
    let ts = result.created_at as i64;
    let index = index + usize::from(assistant);
    if responses.is_empty() && !assistant {
        items.push(DisplayItem::ToolUse {
            key: format!("tool-ts{ts}-{index}-{ts}"),
            tool_name: "tool".into(),
            comm: None,
            call_entry: None,
            result_entry: Some(Box::new(result.clone())),
        });
    }
    for (idx, part) in responses.into_iter().enumerate() {
        let Some(part) = part else { continue };
        let id = call_id(part)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ts{ts}-{index}-{idx}"));
        // A bare provider ID is not a human-readable tool name.
        let name = tool_name_from_fields(part, RESPONSE_NAME_FIELDS)
            .filter(|n| *n != id)
            .unwrap_or_else(|| "tool".into());
        append_result(items, result, part, &id, name, graph);
    }
    append_integration_embeds(items, result);
}

fn append_result(
    items: &mut Vec<DisplayItem>,
    result: &HistoryEntry,
    part: &Value,
    id: &str,
    name: String,
    graph: &GraphState,
) {
    let ts = result.created_at as i64;
    if name == "publish_scene" {
        if let Some(scene) = part.get("content").and_then(ScenePublication::from_result) {
            items.push(DisplayItem::Scene {
                id: format!("scene-{id}-{ts}"),
                timestamp: ts,
                scene,
            });
            return;
        }
    }
    items.push(DisplayItem::ToolUse {
        key: format!("tool-{id}-{ts}"),
        comm: comm_label(&name, None, graph),
        tool_name: name,
        call_entry: None,
        result_entry: Some(Box::new(with_content(
            result,
            wrap_single_part("ToolResponse", part),
        ))),
    });
}

/// Non-empty text/reasoning parts from a mixed Assistant content array, for
/// splitting "thinking out loud" text into a bubble ahead of the tool call.
/// `None` if there's no text content worth rendering.
fn extract_text_parts(content: &Value) -> Option<Value> {
    let arr = content.as_array()?;
    let is_reasoning = |item: &Value| {
        item.get("ReasoningContent")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    };
    let parts: Vec<Value> = arr
        .iter()
        .filter(|item| get_text(item).is_some() || is_reasoning(item))
        .cloned()
        .collect();
    let has_content = parts
        .iter()
        .any(|item| get_text(item).is_some_and(|s| !s.trim().is_empty()) || is_reasoning(item));
    if has_content {
        Some(Value::Array(parts))
    } else {
        None
    }
}

/// Name fields probed on tool-call parts, in priority order.
const CALL_NAME_FIELDS: &[&str] = &["fn_name", "name", "function", "function_name", "tool_name"];
/// Name fields probed on tool-response parts, in priority order.
const RESPONSE_NAME_FIELDS: &[&str] = &["fn_name", "name", "tool_name"];

/// Resolve a tool name via the field cascade, falling back to the call_id
/// prefix (`"bash:0"` → `"bash"`). `None` if neither is present.
fn tool_name_from_fields(part: &Value, fields: &[&str]) -> Option<String> {
    if let Some(n) = fields
        .iter()
        .find_map(|f| part.get(*f).and_then(|v| v.as_str()))
    {
        return Some(n.to_string());
    }
    let call_id = part.get("call_id").and_then(|c| c.as_str())?;
    Some(match call_id.rsplit_once(':') {
        Some((name, _)) => name.to_string(),
        None => call_id.to_string(),
    })
}

fn append_integration_embeds(items: &mut Vec<DisplayItem>, row: &HistoryEntry) {
    let ids = row.tool_integration_ids();
    if !ids.is_empty() {
        let row_id = row.seq.unwrap_or(row.created_at as i64);
        items.push(DisplayItem::IntegrationEmbeds {
            key: format!("tool-integrations-{row_id}"),
            integration_ids: ids.to_vec(),
        });
    }
}

/// Wrap one ToolCall/ToolResponse part as a synthetic single-part content
/// array so existing Array-content renderers work on split parallel calls.
fn wrap_single_part(key: &str, part: &Value) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), part.clone());
    Value::Array(vec![Value::Object(m)])
}

fn batch_item(item: DisplayItem) -> ToolBatchItem {
    let DisplayItem::ToolUse {
        key,
        comm,
        call_entry,
        result_entry,
        ..
    } = item
    else {
        unreachable!("only tool rows enter a batch")
    };
    ToolBatchItem {
        key,
        comm,
        call_entry,
        result_entry: result_entry.map(|entry| *entry),
    }
}

pub(super) fn coalesce_tool_runs(items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    let mut out = Vec::with_capacity(items.len());
    let mut rows = items.into_iter().peekable();
    while let Some(first) = rows.next() {
        let DisplayItem::ToolUse { tool_name, .. } = &first else {
            out.push(first);
            continue;
        };
        let same = |item: &DisplayItem| matches!(item, DisplayItem::ToolUse { tool_name: other, .. } if other == tool_name);
        let Some(second) = rows.next_if(same) else {
            out.push(first);
            continue;
        };
        let tool_name = tool_name.clone();
        let mut batch = vec![batch_item(first), batch_item(second)];
        while let Some(next) = rows.next_if(|item| {
            matches!(item, DisplayItem::ToolUse { tool_name: other, .. } if *other == tool_name)
        }) {
            batch.push(batch_item(next));
        }
        out.push(DisplayItem::ToolUseBatch {
            key: format!("batch-{tool_name}-{}", batch[0].key),
            comm_label: comm_batch_header(&tool_name, &batch),
            tool_name,
            items: batch,
        });
    }
    out
}

pub(super) fn coalesce_singleton_tool_runs(items: Vec<DisplayItem>) -> Vec<DisplayItem> {
    // Comm rows keep their custom copy; same-name batches already have a header.
    let groupable = |item: &DisplayItem| matches!(item, DisplayItem::ToolUse { tool_name, .. } if !is_comm_tool(tool_name));
    let mut out = Vec::with_capacity(items.len());
    let mut rows = items.into_iter().peekable();
    while let Some(first) = rows.next() {
        if !groupable(&first) || !rows.peek().is_some_and(groupable) {
            out.push(first);
            continue;
        }
        let mut group = vec![first];
        while let Some(next) = rows.next_if(groupable) {
            group.push(next);
        }
        out.push(DisplayItem::ToolUseGroup {
            key: format!("group-{}", group[0].key()),
            items: group,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn missing_ids_cannot_steal_a_later_calls_named_response() {
        let legacy = json!({});
        let named = json!({"call_id": "b"});
        let mut responses = [Some(&named)];
        assert_eq!(
            pair_responses(&[&legacy, &named], &mut responses),
            [None, Some(&named)]
        );
        assert_eq!(responses, [None]);
    }

    proptest! {
        #[test]
        fn every_response_is_either_matched_once_or_preserved_as_an_orphan(
            calls in prop::collection::vec(prop::option::of(0u8..5), 0..20),
            results in prop::collection::vec(prop::option::of(0u8..5), 0..20),
        ) {
            let calls: Vec<_> = calls.iter().map(|id| json!({"call_id": id.map(|n| n.to_string())})).collect();
            let results: Vec<_> = results.iter().enumerate().map(|(i,id)| json!({"call_id": id.map(|n| n.to_string()), "slot": i})).collect();
            let mut remaining: Vec<_> = results.iter().map(Some).collect();
            let paired = pair_responses(&calls.iter().collect::<Vec<_>>(), &mut remaining);
            for (call, result) in calls.iter().zip(&paired) {
                if let (Some(expected), Some(actual)) = (call_id(call), result.and_then(call_id)) {
                    prop_assert_eq!(actual, expected);
                }
            }
            let mut slots: Vec<_> = paired.into_iter().chain(remaining).flatten()
                .map(|row| row["slot"].as_u64().unwrap() as usize).collect();
            slots.sort_unstable();
            prop_assert_eq!(slots, (0..results.len()).collect::<Vec<_>>());
        }
    }
}

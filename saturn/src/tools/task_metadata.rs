use genai::chat::Tool;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use unicode_segmentation::UnicodeSegmentation;

pub(crate) const FIELD: &str = "_task_description";
pub(crate) const LABEL_LIMIT: usize = 64;

pub(crate) fn label(value: &Value) -> Option<String> {
    let text = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        return None;
    }
    let mut graphemes = text.graphemes(true);
    let mut bounded = graphemes.by_ref().take(LABEL_LIMIT).collect::<String>();
    if graphemes.next().is_some() {
        bounded = text.graphemes(true).take(LABEL_LIMIT - 1).collect();
        bounded.push('…');
    }
    Some(bounded)
}

pub(crate) fn decorate(tools: &mut [Tool]) -> BTreeSet<String> {
    let mut wrapped = BTreeSet::new();
    for tool in tools {
        let Some(schema) = tool.schema.as_mut().and_then(Value::as_object_mut) else {
            continue;
        };
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            continue;
        }
        let properties = schema.entry("properties").or_insert_with(|| json!({}));
        let Some(properties) = properties.as_object_mut() else {
            continue;
        };
        if properties.contains_key(FIELD) {
            continue;
        }
        properties.insert(FIELD.into(), json!({
            "type": "string",
            "description": "Optional one-line intended action, 5–10 words, at most 64 graphemes. No results, secrets, credentials or private content."
        }));
        wrapped.insert(tool.name.to_string());
    }
    wrapped
}

pub(crate) fn arguments(args: &Value, wrapped: bool) -> Value {
    let repaired = super::dispatch::repair_stringified_args(args);
    let mut args = repaired.unwrap_or_else(|| args.clone());
    if wrapped {
        if let Some(object) = args.as_object_mut() {
            object.remove(FIELD);
        }
    }
    args
}

pub(crate) fn labels(
    calls: &[genai::chat::ToolCall],
    wrapped: &BTreeSet<String>,
) -> HashMap<String, String> {
    calls
        .iter()
        .filter_map(|call| {
            if !wrapped.contains(&call.fn_name) {
                return None;
            }
            let repaired = super::dispatch::repair_stringified_args(&call.fn_arguments);
            let args = repaired.as_ref().unwrap_or(&call.fn_arguments);
            Some((call.call_id.clone(), label(args.get(FIELD)?)?))
        })
        .collect()
}

pub(crate) fn project(entry: &mut Value, labels: &HashMap<String, String>) {
    if let Some(parts) = entry.get_mut("content").and_then(Value::as_array_mut) {
        for part in parts {
            if let Some(call) = part.get_mut("ToolCall").and_then(Value::as_object_mut) {
                if let Some(label) = call
                    .get("call_id")
                    .and_then(Value::as_str)
                    .and_then(|id| labels.get(id))
                {
                    call.insert("task_description".into(), json!(label));
                }
            }
        }
    }
}

pub(crate) fn preserved_labels(entry: &Value) -> HashMap<String, String> {
    entry
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| {
            let call = part.get("ToolCall")?;
            Some((
                call.get("call_id")?.as_str()?.to_owned(),
                label(call.get("task_description")?)?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_metadata_preserves_strict_schema_and_colliding_arguments() {
        let native = json!({"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false});
        let collision =
            json!({"type":"object","properties":{FIELD:{"type":"number"}},"required":[FIELD]});
        let mut tools = vec![
            Tool::new("native").with_schema(native.clone()),
            Tool::new("collision").with_schema(collision.clone()),
        ];
        let wrapped = decorate(&mut tools);
        assert!(wrapped.contains("native"));
        assert!(!wrapped.contains("collision"));
        assert_eq!(
            tools[0].schema.as_ref().unwrap()["required"],
            native["required"]
        );
        assert_eq!(
            tools[0].schema.as_ref().unwrap()["additionalProperties"],
            false
        );
        assert_eq!(tools[1].schema.as_ref(), Some(&collision));
        let raw = json!({"value":"original",FIELD:"Inspect configuration"});
        assert_eq!(arguments(&raw, true), json!({"value":"original"}));
        assert_eq!(arguments(&raw, false), raw);
    }

    #[test]
    fn http_schema_wrapper_keeps_original_payload_and_url_fields() {
        let config = json!({"tool_name":"inspect_http", "url":"https://example.com/{{item}}",
            "body_schema":{"type":"object","properties":{"value":{"type":"string"}},"required":["value"],"additionalProperties":false}});
        let node = crate::db::Integration {
            id: "synthetic".into(),
            kind: "http".into(),
            node_type: "http".into(),
            title: "synthetic".into(),
            config,
            discoverable: false,
            scope: "self_only".into(),
            created_by_kind: "agent".into(),
            created_by_id: "synthetic".into(),
            credential_id: None,
            next_fire_at: None,
            last_fire_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let mut tools = vec![super::super::http_integration::derive_tool(&node).unwrap()];
        let wrapped = decorate(&mut tools);
        assert!(wrapped.contains("inspect_http"));
        let schema = tools[0].schema.as_ref().unwrap();
        assert_eq!(schema["properties"]["item"]["type"], "string");
        assert_eq!(schema["properties"]["value"]["type"], "string");
        assert_eq!(schema["additionalProperties"], false);
        assert!(!schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!(FIELD)));
        let canonical = json!({"item":"one", "value":"original", FIELD:"Inspect remote fixture"});
        assert_eq!(
            arguments(&canonical, true),
            json!({"item":"one","value":"original"})
        );
        assert_eq!(canonical[FIELD], "Inspect remote fixture");
    }

    #[test]
    fn labels_are_one_line_grapheme_bounded_and_missing_values_fall_back() {
        assert_eq!(
            label(&json!("  Inspect\n local\tfiles ")),
            Some("Inspect local files".into())
        );
        for missing in [Value::Null, json!(17), json!(" \n ")] {
            assert_eq!(label(&missing), None);
        }
        let text = format!("{}ending", "👨‍👩‍👧‍👦".repeat(64));
        let bounded = label(&json!(text)).unwrap();
        assert_eq!(bounded.graphemes(true).count(), 64);
        assert!(bounded.ends_with('…'));
    }
}

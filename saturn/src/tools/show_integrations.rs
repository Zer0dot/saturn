use std::collections::HashSet;

use genai::chat::Tool;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{ToolContext, ToolResult};

pub fn tool() -> Tool {
    Tool::new("show_integrations")
        .with_description("Show integrations in chat for actions like MCP authorization.")
        .with_schema(json!({
            "type": "object",
            "properties": {
                "ids": {
                    "type": "array", "items": {"type": "string"}, "minItems": 1,
                    "description": "Integration IDs. Omit to show all integrations available to you."
                }
            },
            "additionalProperties": false
        }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    ids: Option<Vec<String>>,
}

fn select_ids(available: Vec<String>, args: &Value) -> Result<Vec<String>, &'static str> {
    if !args.is_object() {
        return Err("Pass an object with only an optional 'ids' array");
    }
    let input: Input = serde_json::from_value(args.clone())
        .map_err(|_| "Pass an object with only an optional 'ids' array")?;
    let Some(ids) = input.ids else {
        return if args.get("ids").is_some() {
            Err("'ids' must be a non-empty array")
        } else {
            Ok(available)
        };
    };
    if ids.is_empty() {
        return Err("'ids' must be a non-empty array");
    }
    let allowed: HashSet<_> = available.iter().collect();
    if ids.iter().any(|id| !allowed.contains(id)) {
        return Err("One or more integrations are not available to this agent");
    }
    let mut seen = HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value, shown: &mut Vec<String>) -> ToolResult {
    let available = match crate::db::get_integrations_for_agent(ctx.pool, ctx.agent_id).await {
        Ok(mut rows) => {
            rows.sort_unstable_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
            rows.into_iter().map(|row| row.id).collect()
        }
        Err(error) => {
            tracing::warn!(%error, "could not read integrations to show");
            return ToolResult::Error("Could not read available integrations".into());
        }
    };
    match select_ids(available, args) {
        Ok(ids) => {
            let count = ids.len();
            shown.extend(ids);
            ToolResult::Success(json!({"shown": count}))
        }
        Err(error) => ToolResult::Error(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_reachable_ids_in_requested_order() {
        let reachable = || vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(
            select_ids(reachable(), &json!({})).unwrap(),
            ["a", "b", "c"]
        );
        assert_eq!(
            select_ids(reachable(), &json!({"ids":["c","a","c"]})).unwrap(),
            ["c", "a"]
        );
        for args in [
            json!({"ids":["a","other"]}),
            json!({"ids":[]}),
            json!({"ids":null}),
            json!({"url":"https://example.test"}),
            json!({"status":"connected"}),
        ] {
            assert!(select_ids(reachable(), &args).is_err(), "{args}");
        }
    }
}

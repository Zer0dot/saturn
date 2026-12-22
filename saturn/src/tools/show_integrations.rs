use std::collections::HashSet;

use genai::chat::Tool;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{ToolContext, ToolOut};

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
    let ids = match input.ids {
        Some(ids) if !ids.is_empty() => ids,
        None if args.get("ids").is_none() => return Ok(available),
        _ => return Err("'ids' must be a non-empty array"),
    };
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

pub async fn exec(ctx: &ToolContext<'_>, args: &Value, shown: &mut Vec<String>) -> ToolOut {
    let mut rows = crate::db::get_integrations_for_agent(ctx.pool, ctx.agent_id)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read integrations to show");
            "Could not read available integrations"
        })?;
    rows.sort_unstable_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    let ids = select_ids(rows.into_iter().map(|row| row.id).collect(), args)?;
    let count = ids.len();
    shown.extend(ids);
    Ok(json!({"shown": count}))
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

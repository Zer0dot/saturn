//! edit_file tool - surgical find-and-replace with optimistic concurrency.

use super::file_lock;
use super::protected::validate_agent_tool_path;
use super::read_file::{read_verified, resolve_path, write_and_track, WriteMode};
use super::{ToolContext, ToolResult};
use genai::chat::Tool;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::debug;

const MAX_EDITS: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edit<'a> {
    pub old_string: &'a str,
    pub new_string: &'a str,
}

pub(crate) fn batch(args: &Value) -> Result<Vec<Edit<'_>>, String> {
    if ["old_string", "new_string", "replace_all"]
        .iter()
        .any(|key| args.get(key).is_some())
    {
        return Err("Use either edits or a single replacement, not both".into());
    }
    let items = args["edits"]
        .as_array()
        .filter(|a| (1..=MAX_EDITS).contains(&a.len()))
        .ok_or_else(|| format!("edits must contain 1–{MAX_EDITS} replacements"))?;
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            if !item.is_object() {
                return Err(format!("edits[{i}] must be an object"));
            }
            let edit = Edit::deserialize(item).map_err(|_| {
                format!("edits[{i}] requires only old_string and new_string strings")
            })?;
            if edit.old_string.is_empty() {
                return Err(format!("edits[{i}]: old_string must not be empty"));
            }
            Ok(edit)
        })
        .collect()
}

fn apply(contents: &str, args: &Value) -> Result<(String, usize), String> {
    if args.get("edits").is_none() {
        let old = args["old_string"].as_str().ok_or("Missing 'old_string'")?;
        let new = args["new_string"].as_str().ok_or("Missing 'new_string'")?;
        if old.is_empty() {
            return Err("old_string must not be empty".into());
        }
        let all = match args.get("replace_all") {
            None => false,
            Some(v) => v.as_bool().ok_or("replace_all must be a boolean")?,
        };
        let count = contents.matches(old).count();
        if count == 0 {
            return Err("old_string not found in file".into());
        }
        if !all && count == 1 && contents.find(old) != contents.rfind(old) {
            return Err(
                "old_string has overlapping matches. Provide more context to make it unique."
                    .into(),
            );
        }
        if !all && count > 1 {
            return Err(format!("old_string found {count} times. Use replace_all=true or provide more context to make it unique."));
        }
        return Ok((contents.replace(old, new), count));
    }

    let mut spans = Vec::new();
    for (i, edit) in batch(args)?.into_iter().enumerate() {
        let old = edit.old_string;
        let start = contents
            .find(old)
            .ok_or_else(|| format!("edits[{i}]: old_string not found in file"))?;
        // match_indices would miss overlapping occurrences.
        if contents.rfind(old) != Some(start) {
            return Err(format!("edits[{i}]: old_string is not unique"));
        }
        spans.push((start, start + old.len(), i, edit.new_string));
    }
    spans.sort_unstable_by_key(|span| span.0);
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(format!(
                "edits[{}] and edits[{}] overlap",
                pair[0].2, pair[1].2
            ));
        }
    }
    let mut output = String::with_capacity(contents.len());
    let mut cursor = 0;
    for &(start, end, _, new) in &spans {
        output.push_str(&contents[cursor..start]);
        output.push_str(new);
        cursor = end;
    }
    output.push_str(&contents[cursor..]);
    Ok((output, spans.len()))
}

pub fn tool() -> Tool {
    Tool::new("edit_file")
        .with_description(
            "Guarded replacements: unique, disjoint edits against one original OR one old_string/new_string pair (unique unless replace_all).",
        )
        .with_schema(json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit. Relative paths resolve in your private workspace; use absolute paths for files elsewhere (e.g. the shared workspace)."
                },
                "old_string": {
                    "type": "string",
                    "minLength": 1, "description": "Exact text to find and replace"
                },
                "new_string": {
                    "type": "string",
                    "description": "Replacement text"
                },
                "edits": {
                    "type": "array", "minItems": 1, "maxItems": MAX_EDITS,
                    "items": {
                        "type": "object", "additionalProperties": false,
                        "properties": {
                            "old_string": {"type": "string", "minLength": 1},
                            "new_string": {"type": "string"}
                        },
                        "required": ["old_string", "new_string"]
                    }
                },
                "expected_hash": {
                    "type": "string",
                    "description": "SHA256 hash from a prior read_file call"
                },
                "replace_all": {
                    "type": "boolean",
                    "description": "Replace all occurrences (default: false)"
                }
            },
            "required": ["path", "expected_hash"]
        }))
}

pub async fn exec(ctx: &ToolContext<'_>, args: &Value) -> ToolResult {
    let Some(path_str) = args.get("path").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'path'".into());
    };
    let Some(expected_hash) = args.get("expected_hash").and_then(|v| v.as_str()) else {
        return ToolResult::Error("Missing 'expected_hash'".into());
    };
    let path = resolve_path(ctx, path_str);
    let abs_path = path.to_string_lossy().to_string();

    if let Err(e) = validate_agent_tool_path(ctx, &path, "edited").await {
        return ToolResult::Error(e);
    }

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        "edit_file: starting"
    );

    // Serialize writes to the same path to prevent TOCTOU races
    let lock = file_lock(&abs_path);
    let path_guard = lock.lock_owned().await;

    let verified =
        match read_verified(ctx, &path, path_str, &abs_path, expected_hash, "editing").await {
            Ok(verified) => verified,
            Err(e) => return e,
        };
    let (new_contents, replacements) = match apply(&verified.contents, args) {
        Ok(result) => result,
        Err(error) => return ToolResult::Error(error),
    };

    let new_hash = match write_and_track(
        ctx,
        &path,
        path_str,
        &abs_path,
        &new_contents,
        WriteMode::Replace(verified),
        path_guard,
    )
    .await
    {
        Ok(h) => h,
        Err(e) => return e,
    };

    debug!(
        agent_id = %ctx.agent_id,
        path = %abs_path,
        new_hash = %new_hash,
        replacements = %replacements,
        "edit_file: complete"
    );

    ToolResult::Success(json!({
        "new_hash": new_hash,
        "replacements": replacements
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn disjoint_edits_ignore_order_and_replacement_matches(
            middle in "[a-z]{0,40}", left in ".{0,40}", right in ".{0,40}",
        ) {
            let contents = format!("a左{middle}右b");
            let first = json!({"old_string":"左", "new_string":format!("右{left}")});
            let second = json!({"old_string":"右", "new_string":right});
            let expected = format!("a右{left}{middle}{right}b");
            for args in [json!({"edits":[first,second]}), json!({"edits":[second,first]})] {
                let (result,count) = apply(&contents,&args).unwrap();
                prop_assert_eq!(&result, &expected);
                prop_assert_eq!(count, 2);
            }
        }
    }
}

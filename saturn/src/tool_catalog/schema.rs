//! Version 1 deliberately supports a closed, local subset of JSON Schema.
//! Never ignore unsupported constraints or fetch a schema reference.
use serde_json::Value;
use std::collections::HashSet;

const FILE_FORMAT: &str = "workspace-file";

pub(super) fn check(schema: &Value, depth: usize, is_output: bool) -> Result<(), String> {
    if depth > 12 {
        return Err("schema nesting exceeds 12 levels".into());
    }
    if schema.is_boolean() {
        return Ok(());
    }
    let obj = schema
        .as_object()
        .ok_or("schema must be an object or boolean")?;
    for (key, val) in obj {
        let valid = match key.as_str() {
            "title" | "description" => val.is_string(),
            "format" => {
                if !is_output
                    || val.as_str() != Some(FILE_FORMAT)
                    || obj.get("type").and_then(Value::as_str) != Some("string")
                {
                    return Err("only output strings may use format: workspace-file".into());
                }
                true
            }
            "type" => matches!(
                val.as_str(),
                Some("array" | "object" | "string" | "integer" | "number" | "boolean" | "null")
            ),
            "enum" => val.as_array().is_some_and(|a| !a.is_empty()),
            "properties" => {
                for sub in val
                    .as_object()
                    .ok_or("properties must be an object")?
                    .values()
                {
                    check(sub, depth + 1, is_output)?;
                }
                true
            }
            "required" => val.as_array().is_some_and(|a| {
                let mut seen = HashSet::new();
                a.iter().all(|v| v.as_str().is_some_and(|s| seen.insert(s)))
            }),
            "additionalProperties" => val.is_boolean(),
            "items" => {
                check(val, depth + 1, is_output)?;
                true
            }
            _ => return Err(format!("unsupported schema keyword: {key}")),
        };
        if !valid {
            return Err(format!("invalid schema keyword: {key}"));
        }
    }
    Ok(())
}

/// Validate a value against a checked v1 schema (no remote refs or regexps).
pub fn validate_value(schema: &Value, value: &Value) -> Result<(), String> {
    fn matches(s: &Value, v: &Value) -> bool {
        if let Some(allowed) = s.as_bool() {
            return allowed;
        }
        let kind = match s["type"].as_str() {
            None => true,
            Some("object") => v.is_object(),
            Some("array") => v.is_array(),
            Some("string") => v.is_string(),
            Some("number") => v.is_number(),
            Some("integer") => {
                v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0)
            }
            Some("boolean") => v.is_boolean(),
            Some("null") => v.is_null(),
            _ => false,
        };
        if !kind || s["enum"].as_array().is_some_and(|a| !a.contains(v)) {
            return false;
        }
        if let Some(obj) = v.as_object() {
            if s["required"].as_array().is_some_and(|a| {
                a.iter()
                    .any(|key| !obj.contains_key(key.as_str().unwrap_or_default()))
            }) {
                return false;
            }
            for (key, val) in obj {
                match s["properties"].get(key) {
                    Some(sub) if !matches(sub, val) => return false,
                    None if s["additionalProperties"] == false => return false,
                    _ => (),
                }
            }
        }
        !matches!((s.get("items"),v.as_array()), (Some(item), Some(a)) if a.iter().any(|x| !matches(item,x)))
    }
    if matches(schema, value) {
        Ok(())
    } else {
        Err("value does not match the declared schema".into())
    }
}

/// Borrow only explicitly declared file references from a validated output.
/// These are untrusted paths; the gateway resolves them with caller authority.
pub fn file_references<'a>(schema: &Value, output: &'a Value) -> Vec<&'a str> {
    fn visit<'a>(schema: &Value, value: &'a Value, refs: &mut Vec<&'a str>) {
        match value {
            Value::String(s) if schema["format"].as_str() == Some(FILE_FORMAT) => refs.push(s),
            Value::Object(fields) => {
                if let Some(props) = schema["properties"].as_object() {
                    for (key, sub) in props {
                        if let Some(child) = fields.get(key) {
                            visit(sub, child, refs);
                        }
                    }
                }
            }
            Value::Array(values) => {
                if let Some(item) = schema.get("items") {
                    for child in values {
                        visit(item, child, refs);
                    }
                }
            }
            _ => (),
        }
    }
    let mut refs = Vec::new();
    visit(schema, output, &mut refs);
    refs
}

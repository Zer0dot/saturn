use crate::{api::AppState, db};
use serde_json::{json, Value};

fn sensitive(key: &str) -> bool {
    let key = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect::<String>();
    key.contains("secret")
        || key.contains("password")
        || key.contains("passwd")
        || key.contains("credential")
        || key.contains("authorization")
        || key.contains("token")
        || key.contains("apikey")
        || key.contains("privatekey")
        || key.contains("accesskey")
        || key == "key"
        || key == "cookie"
        || key == "setcookie"
        || key == "env"
        || key == "environment"
}

fn secret_strings(value: &Value, values: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            if !s.is_empty() {
                values.push(s.clone());
            }
        }
        Value::Array(items) => {
            for item in items {
                secret_strings(item, values);
            }
        }
        Value::Object(items) => {
            for value in items.values() {
                secret_strings(value, values);
            }
        }
        _ => {}
    }
}
fn config_secrets(config: &Value, values: &mut Vec<String>) {
    match config {
        Value::Object(items) => {
            for (key, value) in items {
                if sensitive(key)
                    && ![
                        "credential_status",
                        "credential_refs",
                        "credential_lookup_name",
                        "env_var_names",
                        "credential_names",
                    ]
                    .contains(&key.as_str())
                {
                    secret_strings(value, values);
                } else {
                    config_secrets(value, values);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                config_secrets(item, values);
            }
        }
        _ => {}
    }
}

pub(super) async fn referenced_secrets(
    state: &AppState,
    row: &db::Integration,
) -> Result<Vec<String>, ()> {
    let mut ids = Vec::new();
    let mut names = Vec::new();
    let mut secrets = Vec::new();
    config_secrets(&row.config, &mut secrets);
    if let Some(id) = &row.credential_id {
        ids.push(id.clone());
    }
    if let Some(name) = row
        .config
        .get("credential_lookup_name")
        .and_then(Value::as_str)
    {
        names.push(name.to_owned());
    }
    if let Some(refs) = row.config.get("credential_refs").and_then(Value::as_array) {
        for reference in refs {
            if let Some(id) = reference
                .get("source_credential_id")
                .and_then(Value::as_str)
            {
                ids.push(id.to_owned());
            } else if let Some(name) = reference
                .get("source_credential_name")
                .and_then(Value::as_str)
            {
                names.push(name.to_owned());
            }
        }
    }
    if row.kind == "mcp" {
        if let Some(vars) = row.config.get("env_var_names").and_then(Value::as_array) {
            for var in vars.iter().filter_map(Value::as_str) {
                names.push(format!("mcp:{}:{var}", row.id));
            }
        }
    }
    let id_refs = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let name_refs = names.iter().map(String::as_str).collect::<Vec<_>>();
    let by_id = db::get_encrypted_credentials_by_ids(&state.pool, &id_refs)
        .await
        .map_err(|_| ())?;
    let by_name = db::get_encrypted_credentials_by_names(&state.pool, &name_refs)
        .await
        .map_err(|_| ())?;
    // Unresolved references fail closed rather than project potentially unsanitized text.
    if ids.iter().any(|id| !by_id.contains_key(id))
        || names.iter().any(|name| !by_name.contains_key(name))
    {
        return Err(());
    }
    for bytes in by_id.values().chain(by_name.values()) {
        secrets.push(crate::credentials::decrypt(&state.credential_key, bytes).map_err(|_| ())?);
    }
    secrets.retain(|value| !value.is_empty());
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    Ok(secrets)
}

pub(super) fn value(input: &Value, secrets: &[String], depth: usize) -> Value {
    if depth > 6 {
        return json!("[detail depth limit]");
    }
    match input {
        Value::String(text) => json!(text_value(text, secrets, depth)),
        Value::Object(items) => Value::Object(
            items
                .iter()
                .take(64)
                .map(|(key, input)| {
                    (
                        key.clone(),
                        if sensitive(key) {
                            json!("[REDACTED]")
                        } else {
                            value(input, secrets, depth + 1)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(items) => {
            let mut next_sensitive = false;
            Value::Array(
                items
                    .iter()
                    .take(64)
                    .map(|item| {
                        let redact = next_sensitive;
                        next_sensitive = item.as_str().is_some_and(|s| {
                            s.starts_with('-') && sensitive(s) && !s.contains('=')
                        });
                        if redact {
                            json!("[REDACTED]")
                        } else {
                            value(item, secrets, depth + 1)
                        }
                    })
                    .collect(),
            )
        }
        _ => input.clone(),
    }
}

fn text_value(input: &str, secrets: &[String], depth: usize) -> String {
    if input.len() > 262_144 {
        return "[detail text size limit]".into();
    }
    let mut text = input.to_string();
    for secret in secrets {
        text = text.replace(secret, "[REDACTED]");
    }
    if depth < 6 {
        if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) =
            serde_json::from_str::<Value>(&text)
        {
            return value(&parsed, secrets, depth + 1)
                .to_string()
                .chars()
                .take(8192)
                .collect();
        }
    }
    // Conservative line redaction for shell/header/URL key assignments. This
    // is not a universal detector for arbitrary secrets in user-authored text.
    text.lines()
        .map(|line| {
            let words = line
                .split_inclusive(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'));
            let mut offset = 0;
            for word in words {
                let token = word.trim_end_matches(|c: char| {
                    !(c.is_ascii_alphanumeric() || c == '_' || c == '-')
                });
                if sensitive(token)
                    || token.eq_ignore_ascii_case("bearer")
                    || token.eq_ignore_ascii_case("basic")
                {
                    return format!("{}[REDACTED]", &line[..offset]);
                }
                offset += word.len();
            }
            // Basic userinfo is never useful in a read-only integration detail.
            if let Some(scheme) = line.find("://") {
                let start = scheme + 3;
                let end = line[start..]
                    .find(['/', ' ', '\t', '?', '#'])
                    .map(|i| start + i)
                    .unwrap_or(line.len());
                if let Some(at) = line[start..end].find('@') {
                    return format!("{}[REDACTED]{}", &line[..start], &line[start + at..]);
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(8192)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_key_variants_shell_flags_authorization_and_known_values_are_scrubbed() {
        let input = json!({"safe":"inspect", "nested":{"cLiEnT_sEcReT":"STRUCTURED_SENTINEL"}, "headers":"Authorization: Bearer HEADER_SENTINEL", "args":["--api-key", "ARG_SENTINEL", "normal"], "command":"curl ?access_token=QUERY_SENTINEL", "message":"known PLAINTEXT_SENTINEL"});
        let output = value(&input, &["PLAINTEXT_SENTINEL".into()], 0).to_string();
        for secret in [
            "STRUCTURED_SENTINEL",
            "HEADER_SENTINEL",
            "ARG_SENTINEL",
            "QUERY_SENTINEL",
            "PLAINTEXT_SENTINEL",
        ] {
            assert!(!output.contains(secret), "leaked {secret}");
        }
        assert!(output.contains("inspect"));
        assert!(output.contains("normal"));
    }
    #[test]
    fn private_and_access_key_variants_are_redacted_in_nested_json_and_argv() {
        let input = json!({
            "privateKey":"DIRECT_SENTINEL", "nested":{"access-key":"NESTED_SENTINEL"},
            "json":"{\"private_key\":\"JSON_SENTINEL\",\"ordinary\":\"keep\"}",
            "args":["--private-key","ARGV_PRIVATE_SENTINEL","--access-key=ARGV_ACCESS_SENTINEL","ordinary-argument"],
            "command":"run accessKey=COMMAND_SENTINEL"
        });
        let displayed = value(&input, &[], 0).to_string();
        for sentinel in [
            "DIRECT_SENTINEL",
            "NESTED_SENTINEL",
            "JSON_SENTINEL",
            "ARGV_PRIVATE_SENTINEL",
            "ARGV_ACCESS_SENTINEL",
            "COMMAND_SENTINEL",
        ] {
            assert!(!displayed.contains(sentinel), "leaked {sentinel}");
        }
        assert!(displayed.contains("ordinary-argument"));
        assert!(displayed.contains("keep"));
    }

    #[test]
    fn truncation_never_cuts_before_scrubbing_and_unicode_is_bounded() {
        let output = text_value(
            &format!("{} Authorization: Bearer TAIL_SENTINEL", "🦀".repeat(8190)),
            &[],
            0,
        );
        assert!(output.chars().count() <= 8192);
        assert!(!output.contains("TAIL_SENTINEL"));
        assert_eq!(
            text_value(&"x".repeat(262145), &[], 0),
            "[detail text size limit]"
        );
    }
}

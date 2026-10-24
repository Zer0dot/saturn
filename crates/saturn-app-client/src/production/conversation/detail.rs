//! Bounded display text, not a guarantee that arbitrary shell/file output is secret-free.
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

const LIMIT: usize = 32_768;
const REDACTED: &str = "[REDACTED]";

fn sensitive(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    [
        "token",
        "password",
        "passwd",
        "secret",
        "bearer",
        "apikey",
        "authorization",
        "credential",
        "cookie",
        "privatekey",
        "accesskey",
    ]
    .iter()
    .any(|part| key.contains(part))
}
fn protected(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            (key == "purpose"
                && value
                    .as_str()
                    .is_some_and(|purpose| purpose.ends_with("_credential")))
                || protected(value)
        }),
        Value::Array(values) => values.iter().any(protected),
        _ => false,
    }
}
fn scrub_text(text: &str) -> String {
    static AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?im)\b(?:proxy-)?authorization\s*[:=]\s*[^\r\n]+").unwrap());
    static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\b([a-z0-9_-]*(?:token|password|passwd|secret|api[_-]?key|credential)[a-z0-9_-]*)\s*[:=]\s*(?:"[^"]*"|'[^']*'|[^\s&,;]+)"#).unwrap()
    });
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:sk-[A-Za-z0-9_-]+|gh[pousr]_[A-Za-z0-9]+|github_pat_[A-Za-z0-9_]+|xox[baprs]-[A-Za-z0-9-]+|AKIA[A-Z0-9]{16}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)\b").unwrap()
    });
    static BEARER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(bearer|basic)\s+[a-z0-9+/=_\-.]+").unwrap());
    static URL_AUTH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(https?://)[^/\s@:]+:[^@\s/]+@").unwrap());
    let value = AUTH.replace_all(text, "Authorization: [REDACTED]");
    let value = ASSIGNMENT.replace_all(&value, "${1}: [REDACTED]");
    let value = TOKEN.replace_all(&value, REDACTED);
    let value = BEARER.replace_all(&value, "${1} [REDACTED]");
    URL_AUTH.replace_all(&value, "${1}[REDACTED]@").into_owned()
}
fn scrub(value: &Value, depth: usize, private_body: bool) -> Value {
    if depth > 12 {
        return Value::String("[Nested detail omitted]".into());
    }
    if protected(value) {
        return Value::String("Protected credential request payload withheld.".into());
    }
    match value {
        Value::Object(map) => {
            let private_body = private_body
                || map.get("response_mode").and_then(Value::as_str) == Some("private_artifact");
            let mut safe = Map::new();
            for (key, value) in map.iter().take(100) {
                let body = matches!(
                    key.as_str(),
                    "body" | "content" | "data" | "bytes" | "stdout" | "stderr"
                );
                safe.insert(
                    key.clone(),
                    if sensitive(key) {
                        Value::String(REDACTED.into())
                    } else if private_body && body {
                        Value::String("[Private response body withheld]".into())
                    } else {
                        scrub(value, depth + 1, private_body)
                    },
                );
            }
            if map.len() > 100 {
                safe.insert("…".into(), Value::String("More fields omitted".into()));
            }
            Value::Object(safe)
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .take(100)
                .map(|value| scrub(value, depth + 1, private_body))
                .collect(),
        ),
        Value::String(text) => {
            if text.len() <= 256 * 1024 {
                if let Ok(value) = serde_json::from_str::<Value>(text) {
                    if value.is_object() || value.is_array() {
                        return scrub(&value, depth + 1, private_body);
                    }
                }
            }
            Value::String(bounded(&scrub_text(text)))
        }
        value => value.clone(),
    }
}
fn bounded(text: &str) -> String {
    let mut value: String = text.chars().take(LIMIT).collect();
    if value.len() < text.len() {
        value.push_str("\n[More output omitted]");
    }
    value
}

pub(super) fn display(value: &Value) -> String {
    let parsed = value
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let value = parsed.as_ref().unwrap_or(value);
    if protected(value) {
        return "Protected credential request payload withheld.".into();
    }
    let value = scrub(value, 0, false);
    let text = match value {
        Value::String(text) => text,
        value => serde_json::to_string_pretty(&value).unwrap_or_default(),
    };
    bounded(&text)
}

pub(super) fn failed(value: &Value) -> bool {
    let parsed = value
        .as_str()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    let value = parsed.as_ref().unwrap_or(value);
    value.get("error").is_some_and(|error| !error.is_null())
        || value.get("is_error").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn ordinary_commands_files_dynamic_results_and_errors_remain_inspectable() {
        let value = json!({"command":"cargo test", "result":{"stdout":"25 tests passed", "stderr":"warning", "exit_code":0}, "file":"src/main.rs"});
        let text = display(&value);
        for expected in ["cargo test", "25 tests passed", "warning", "src/main.rs"] {
            assert!(text.contains(expected));
        }
        assert!(failed(&json!("{\"error\":\"permission denied\"}")));
        assert!(display(&json!("{\"error\":\"permission denied\"}")).contains("permission denied"));
        assert!(!failed(&json!({"error":null, "status":200})));
    }
    #[test]
    fn nested_keys_json_strings_and_known_text_credentials_are_redacted() {
        let value = json!({"nested":[{"apiKey":"nested-value", "headers":{"AUTHORIZATION":"Bearer header-value"}}],
            "body":"{\"password\":\"string-value\",\"ok\":true}",
            "stdout":"Authorization: Bearer line-value\nurl https://user:url-password@example.com\npassword=assignment-value sk-tokenvalue ghp_githubvalue Bearer bearervalue"});
        let text = display(&value);
        for hidden in [
            "nested-value",
            "header-value",
            "string-value",
            "line-value",
            "url-password",
            "assignment-value",
            "tokenvalue",
            "githubvalue",
            "bearervalue",
        ] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
        assert!(text.contains(REDACTED));
        assert!(text.contains("true"));
    }
    #[test]
    fn known_key_aliases_are_sanitized_in_display_and_its_clipboard_source() {
        for key in [
            "privateKey",
            "private-key",
            "private_key",
            "PRIVATE KEY",
            "accessKey",
            "access-key",
            "access_key",
        ] {
            for value in [
                json!({key:"synthetic-hidden"}),
                json!({"nested":[{key:"synthetic-hidden"}]}),
                json!({"json":serde_json::to_string(&json!({key:"synthetic-hidden"})).unwrap()}),
            ] {
                let displayed_and_copied = display(&value);
                assert!(
                    !displayed_and_copied.contains("synthetic-hidden"),
                    "{key}: {displayed_and_copied}"
                );
                assert!(displayed_and_copied.contains(REDACTED));
            }
        }
    }

    #[test]
    fn protected_payloads_and_private_artifact_bodies_never_enter_display_model() {
        assert!(
            !display(&json!({"purpose":"integration_credential", "value":"never-visible"}))
                .contains("never-visible")
        );
        assert!(!display(
            &json!({"nested": "{\"purpose\":\"mcp_credential\",\"value\":\"never-visible\"}"})
        )
        .contains("never-visible"));
        let text = display(
            &json!({"response_mode":"private_artifact", "body":"never-visible", "size_bytes":123}),
        );
        assert!(!text.contains("never-visible"));
        assert!(text.contains("123"));
    }
    #[test]
    fn untrusted_long_unicode_detail_is_bounded_without_a_raw_fallback() {
        let text = display(&json!({"stdout":"界".repeat(100_000)}));
        assert!(text.len() < LIMIT * 4);
        assert!(text.contains("omitted"));
    }
}

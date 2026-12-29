//! `{credential:NAME}` placeholders in a remote MCP URL's path or query. The
//! stored URL keeps the placeholder; the user-supplied value is substituted
//! (percent-encoded) only when a request is built, and redacted back out of
//! any error text.

use std::collections::HashMap;

use crate::mcp::McpError;

const OPEN: &str = "{credential:";

const MARKER_PREFIX: &str = "saturn-credential-";

fn marker(name: &str) -> String {
    format!("{MARKER_PREFIX}{name}-marker")
}

/// The placeholder names in `template`, in first-seen order.
pub fn names(template: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find(OPEN) {
        let after = &rest[start + OPEN.len()..];
        let end = after
            .find('}')
            .ok_or("unterminated `{credential:` placeholder")?;
        let name = &after[..end];
        crate::tools::create_watcher::validate_env_var_name(name)
            .map_err(|e| format!("credential name '{name}' {e}"))?;
        if name == super::BEARER_ENV {
            return Err(format!("credential name '{name}' is reserved"));
        }
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
        rest = &after[end + 1..];
    }
    Ok(out)
}

/// Validates placement and returns the normalized template: placeholders
/// may sit only in the path or query, never the scheme, authority or
/// fragment.
pub fn normalize(template: &str) -> Result<String, String> {
    let names = names(template)?;
    if names.is_empty() {
        return Ok(template.to_string());
    }
    let authority_end = template
        .find("://")
        .map(|i| {
            let after = i + 3;
            after
                + template[after..]
                    .find(['/', '?', '#'])
                    .unwrap_or(template.len() - after)
        })
        .ok_or("url must be absolute (scheme://host/…)")?;
    let fragment = template.find('#').map(|i| &template[i..]).unwrap_or("");
    if template[..authority_end].contains(OPEN) || fragment.contains(OPEN) {
        return Err("`{credential:NAME}` may appear only in the URL path or query".into());
    }
    let mut marked = template.to_string();
    for name in &names {
        marked = marked.replace(&format!("{OPEN}{name}}}"), &marker(name));
    }
    let parsed = url::Url::parse(&marked).map_err(|e| format!("invalid url: {e}"))?;
    let outside = [
        parsed.scheme(),
        parsed.username(),
        parsed.password().unwrap_or(""),
        parsed.host_str().unwrap_or(""),
        parsed.fragment().unwrap_or(""),
    ];
    if outside
        .iter()
        .any(|part| part.to_ascii_lowercase().contains(MARKER_PREFIX))
    {
        return Err("`{credential:NAME}` may appear only in the URL path or query".into());
    }
    let mut normalized = parsed.to_string();
    for name in &names {
        let inside = format!("{}?{}", parsed.path(), parsed.query().unwrap_or(""));
        if !inside.contains(&marker(name)) {
            return Err(format!("placeholder for '{name}' did not survive parsing"));
        }
        normalized = normalized.replace(&marker(name), &format!("{OPEN}{name}}}"));
    }
    Ok(normalized)
}

/// Percent-encodes every byte outside RFC 3986's unreserved set, so a value
/// can never change the URL's structure.
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `template` with each placeholder replaced by its encoded value.
pub fn substitute(template: &str, secrets: &HashMap<String, String>) -> Result<String, String> {
    let mut url = template.to_string();
    for name in names(template)? {
        let value = secrets
            .get(&name)
            .ok_or_else(|| format!("credential `{name}` not collected yet"))?;
        if value.bytes().all(|b| b == b'.') {
            return Err(format!(
                "credential `{name}` must not be empty, `.` or `..`"
            ));
        }
        url = url.replace(&format!("{OPEN}{name}}}"), &encode(value));
    }
    Ok(url)
}

/// `text` with every secret value (raw or encoded) put back as its
/// placeholder.
pub fn redact(text: &str, secrets: &HashMap<String, String>) -> String {
    let mut out = text.to_string();
    let mut pairs: Vec<(&String, &String)> =
        secrets.iter().filter(|(_, v)| !v.is_empty()).collect();
    pairs.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    for (name, value) in pairs {
        let placeholder = format!("{OPEN}{name}}}");
        out = out.replace(value.as_str(), &placeholder);
        out = out.replace(&encode(value), &placeholder);
    }
    out
}

/// `error` with [`redact`] applied to its text.
pub fn redact_error(error: McpError, secrets: &HashMap<String, String>) -> McpError {
    match secrets.is_empty() {
        true => error,
        false => McpError::Redacted(redact(&error.to_string(), secrets)),
    }
}

/// `value` with [`redact`] applied to every string in it.
pub fn redact_json(
    value: serde_json::Value,
    secrets: &HashMap<String, String>,
) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(s) => Value::String(redact(&s, secrets)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| redact_json(v, secrets)).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (redact(&k, secrets), redact_json(v, secrets)))
                .collect(),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_forms_that_parse_the_placeholder_into_the_host_are_refused() {
        for url in [
            "https:///{credential:tok}/mcp",
            "https:////{credential:tok}/mcp",
            "https:///{credential:TOKEN}",
            "https:{credential:tok}/mcp",
        ] {
            assert!(normalize(url).is_err(), "{url} accepted");
        }
    }

    #[test]
    fn dot_segment_values_are_refused() {
        for value in [".", "..", ""] {
            let secrets = HashMap::from([("T".into(), value.into())]);
            assert!(substitute("https://x.test/a/{credential:T}/mcp", &secrets).is_err());
        }
    }

    #[test]
    fn json_redaction_reaches_nested_strings() {
        let value = serde_json::json!({"content": [{"text": "token s3cret here"}], "s3cret": 1});
        let out = redact_json(value, &secrets("s3cret")).to_string();
        assert!(!out.contains("s3cret"), "{out}");
    }

    fn secrets(value: &str) -> HashMap<String, String> {
        HashMap::from([("TOKEN".to_string(), value.to_string())])
    }

    #[test]
    fn placeholder_in_scheme_host_port_or_fragment_is_refused() {
        for url in [
            "https://{credential:TOKEN}.example.com/mcp",
            "https://example.com:{credential:TOKEN}/mcp",
            "https://{credential:TOKEN}@example.com/mcp",
            "https://example.com/mcp#{credential:TOKEN}",
            "{credential:TOKEN}://example.com/mcp",
        ] {
            assert!(normalize(url).is_err(), "{url} accepted");
        }
    }

    #[test]
    fn placeholder_in_path_and_query_survives_normalization() {
        let url = "https://Example.com/mcp/{credential:TOKEN}?k={credential:KEY}";
        assert_eq!(
            normalize(url).unwrap(),
            "https://example.com/mcp/{credential:TOKEN}?k={credential:KEY}"
        );
        assert_eq!(names(url).unwrap(), ["TOKEN", "KEY"]);
        assert!(normalize("https://x.test/{credential:1BAD}").is_err());
        assert!(normalize("https://x.test/{credential:MCP_BEARER_TOKEN}").is_err());
    }

    #[test]
    fn substitution_encodes_so_values_cannot_reshape_the_url() {
        let url = substitute(
            "https://x.test/mcp/{credential:TOKEN}",
            &secrets("a/b?c#d@e"),
        )
        .unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("x.test"));
        assert_eq!(parsed.path(), "/mcp/a%2Fb%3Fc%23d%40e");
        assert!(parsed.query().is_none() && parsed.fragment().is_none());
        assert!(substitute("https://x.test/{credential:TOKEN}", &HashMap::new()).is_err());
    }

    #[test]
    fn redaction_removes_raw_and_encoded_values() {
        let text = "GET https://x.test/mcp/s%2Fcret failed; token s/cret";
        assert_eq!(
            redact(text, &secrets("s/cret")),
            "GET https://x.test/mcp/{credential:TOKEN} failed; token {credential:TOKEN}"
        );
    }
}

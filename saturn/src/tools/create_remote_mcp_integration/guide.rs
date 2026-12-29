use crate::mcp::remote::net;
use serde_json::{json, Value};

fn plain_text(s: &str) -> bool {
    !s.trim().is_empty()
        && !s.contains(['<', '>', '{', '}'])
        && !s.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
        && crate::approval::redact::text(s) == s
}

// Only unencoded setup options; never forward a destination or auth parameter.
fn setup_query(query: &str) -> bool {
    let mut seen = std::collections::HashSet::new();
    query.split('&').all(|pair| {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        seen.insert(key)
            && match key {
                "apis" => value.split(',').all(|api| {
                    !api.is_empty()
                        && api.len() <= 48
                        && api.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
                "clientType" => matches!(value, "web" | "desktop" | "native"),
                "isAgent" => matches!(value, "true" | "false"),
                _ => false,
            }
    })
}

fn client_url(raw: &str) -> Option<String> {
    if raw.len() > 2048
        || !raw.is_ascii()
        || !plain_text(raw)
        || !raw.starts_with("https://")
        || raw.contains(['@', '%', '#', '\\', ' '])
    {
        return None;
    }
    let url = net::check_url(raw, net::Reach { loopback: false }).ok()?;
    if url.as_str().contains('%')
        || url.path().contains("//")
        || url.query().is_some_and(|q| !setup_query(q))
    {
        return None;
    }
    let domain = url.domain()?.trim_end_matches('.');
    if !domain.contains('.') || domain.ends_with(".localhost") || url.as_str().len() > 2048 {
        return None;
    }
    Some(url.into())
}

pub(crate) fn validated_guide(value: &Value) -> Result<Value, String> {
    let obj = value.as_object().ok_or("oauth_guide must be an object")?;
    let mut guide = json!({"steps": [], "recommended_scopes": []});
    for (field, v) in obj {
        let (limit, bytes) = match field.as_str() {
            "client_url" => {
                guide[field] = v
                    .as_str()
                    .and_then(client_url)
                    .ok_or(
                        "Use a public HTTPS client_url without credentials, redirects or fragment",
                    )?
                    .into();
                continue;
            }
            "steps" => (12, 512),
            "recommended_scopes" => (32, 256),
            _ => return Err("Unknown oauth_guide field".into()),
        };
        let items = v
            .as_array()
            .filter(|items| items.len() <= limit)
            .ok_or_else(|| format!("{field} must be an array of at most {limit} strings"))?;
        for item in items {
            let safe = item.as_str().is_some_and(|s| {
                s.len() <= bytes
                    && plain_text(s)
                    && if field == "steps" {
                        !s.contains("://")
                    } else {
                        s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._:-/*".contains(&b))
                    }
            });
            if !safe {
                return Err(format!(
                    "Use plain, non-secret {field} entries up to {bytes} bytes each"
                ));
            }
        }
        guide[field] = v.clone();
    }
    Ok(guide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn guides_reject_markup_credentials_ambiguous_links_and_oversized_input() {
        for url in [
            "http://app.example",
            "https://u:p@app.example",
            "https://app.example#secret",
            "https://app.example/?token=private",
            "https://app.example/?redirect_uri=https://evil.example",
            "https://app.example/?next=%2F%2Fevil.example",
            "https://app.example/?apis=ws&client_secret=private",
            "https://app.example/?apis=ws&apis=two",
            "https://app.example/?apis=//evil.example",
            "https://app.example/https://evil.example",
            "https://app.example/`link`",
            "https://127.0.0.1",
            "https://localhost",
            "https://app.example\\@evil.example",
            "javascript:alert(1)",
        ] {
            assert!(validated_guide(&json!({"client_url":url})).is_err());
        }
        for bad in [
            json!(null),
            json!({"steps":[null]}),
            json!({"steps":["<b>app</b>"]}),
            json!({"steps":["client_secret=private"]}),
            json!({"steps":["Bearer private"]}),
            json!({"steps":["abc\u{202e}"]}),
            json!({"steps":["a".repeat(513)]}),
            json!({"steps":vec!["abc";13]}),
            json!({"recommended_scopes":["one two"]}),
            json!({"recommended_scopes":vec!["read";33]}),
        ] {
            assert!(validated_guide(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn steps_may_name_ordinary_paths() {
        let steps: Vec<_> = crate::approval::redact::ORDINARY_PATHS
            .iter()
            .filter(|step| !step.contains("://"))
            .collect();
        let guide = json!({ "steps": steps });
        assert!(validated_guide(&guide).is_ok());
    }

    #[test]
    fn personal_gmail_setup_preserves_public_options_and_scope() {
        let guide = json!({
            "steps": ["Create a web client."],
            "client_url": "https://console.cloud.google.com/auth/overview/personal?apis=ws,wsmcp,tasksmcp&clientType=web&isAgent=true",
            "recommended_scopes": ["https://www.googleapis.com/auth/gmail.labels.readonly"],
        });
        assert_eq!(validated_guide(&guide), Ok(guide));
    }

    proptest! {
        #[test]
        fn stored_guides_revalidate_without_changes(step in "Register [a-zA-Z]{0,60}", host in "[a-zA-Z]{1,20}", scope in "files:[a-z._]{1,24}") {
            let raw = json!({"steps":[step], "client_url":format!("https://{host}.example"), "recommended_scopes":[scope]});
            let stored = validated_guide(&raw).unwrap();
            prop_assert_eq!(&stored["steps"], &raw["steps"]);
            prop_assert_eq!(&stored["recommended_scopes"], &raw["recommended_scopes"]);
            prop_assert_eq!(validated_guide(&stored), Ok(stored));
        }
    }
}

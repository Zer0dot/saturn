use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::{trimmed, Discovered, OAuthRecord};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClientInput {
    server: String,
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    redirect_uri: String,
    scopes: Vec<String>,
    #[serde(default)]
    accept_default_scopes: bool,
    client_id: Option<String>,
    client_secret: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Setup {
    pub server: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub client_saved: bool,
    pub secret_required: bool,
    pub secret_supported: bool,
}

impl Setup {
    pub(super) fn new(
        found: &Discovered,
        server: &str,
        redirect_uri: &str,
        saved: Option<&OAuthRecord>,
    ) -> Result<Self, String> {
        let meta = &found.metadata;
        let parsed = |s: &str| url::Url::parse(s).map_err(|_| "Invalid OAuth URL");
        let auth = parsed(&meta.authorization_endpoint)?;
        let token = parsed(&meta.token_endpoint)?;
        if auth.fragment().is_some()
            || token.fragment().is_some()
            || auth
                .query_pairs()
                .chain(token.query_pairs())
                .any(|(key, _)| {
                    matches!(
                        key.as_ref(),
                        "scope"
                            | "state"
                            | "redirect_uri"
                            | "client_id"
                            | "response_type"
                            | "resource"
                            | "code_challenge"
                            | "code_challenge_method"
                            | "request"
                            | "request_uri"
                    )
                })
        {
            return Err("Authorization URL overrides OAuth parameters".into());
        }
        let methods = meta
            .additional_fields
            .get("token_endpoint_auth_methods_supported");
        // RFC 8414 defaults to client_secret_basic when omitted.
        let supports = |name: &str| match methods {
            None => name == "client_secret_basic",
            Some(methods) => methods
                .as_array()
                .is_some_and(|list| list.iter().any(|v| v == name)),
        };
        let secret_required = !supports("none");
        let secret_supported = supports("client_secret_basic") || supports("client_secret_post");
        if secret_required && !secret_supported {
            return Err("Unsupported OAuth client authentication method".into());
        }
        let mut seen = HashSet::new();
        let mut scopes = Vec::new();
        for scope in &found.scopes {
            if !valid_scope(scope) {
                return Err("Invalid OAuth scope advertised by the server".into());
            }
            if seen.insert(scope) {
                scopes.push(scope.clone());
            }
        }
        Ok(Self {
            server: parsed(server)?.into(),
            issuer: parsed(&found.issuer)?.into(),
            authorization_endpoint: auth.into(),
            token_endpoint: token.into(),
            redirect_uri: redirect_uri.to_string(),
            scopes,
            client_saved: saved.is_some_and(|r| {
                if r.client_secret.is_some() {
                    secret_supported
                } else {
                    !secret_required
                }
            }),
            secret_required,
            secret_supported,
        })
    }

    pub(super) fn select(
        &self,
        input: ClientInput,
        saved: Option<&OAuthRecord>,
    ) -> Result<(String, Option<String>, Vec<String>), String> {
        if self.server != input.server
            || self.issuer != input.issuer
            || self.authorization_endpoint != input.authorization_endpoint
            || self.token_endpoint != input.token_endpoint
            || self.redirect_uri != input.redirect_uri
        {
            return Err("OAuth settings changed; restart setup".into());
        }
        if self.scopes.is_empty() != input.accept_default_scopes
            || !valid_selection(&self.scopes, &input.scopes)
        {
            return Err("Select from the advertised OAuth scopes".into());
        }
        let (id, secret) = match (input.client_id, input.client_secret) {
            (None, None) => {
                let r = saved
                    .filter(|_| self.client_saved)
                    .ok_or("No matching saved OAuth client")?;
                (r.client_id.clone(), r.client_secret.clone())
            }
            (Some(id), secret) => (id, secret),
            (None, Some(_)) => return Err("OAuth client ID required".into()),
        };
        let valid = |s: &str| {
            !s.is_empty() && s.len() <= 4096 && s.trim() == s && !s.chars().any(char::is_control)
        };
        if !valid(&id) || secret.as_deref().is_some_and(|s| !valid(s) || s == id) {
            return Err("Invalid OAuth client credentials".into());
        }
        if self.secret_required && secret.is_none() {
            return Err("OAuth client secret required".into());
        }
        if !self.secret_supported && secret.is_some() {
            return Err("OAuth client secret not supported".into());
        }
        Ok((id, secret, input.scopes))
    }
}

// RFC 6749 §3.3: one advertised option must encode exactly one token.
fn valid_scope(scope: &str) -> bool {
    !scope.is_empty()
        && scope
            .bytes()
            .all(|c| matches!(c, 0x21 | 0x23..=0x5b | 0x5d..=0x7e))
}

pub(super) fn valid_selection(available: &[String], selected: &[String]) -> bool {
    let mut remaining: HashSet<_> = available.iter().collect();
    selected.is_empty() == available.is_empty() && selected.iter().all(|s| remaining.remove(s))
}

pub(super) fn offline_access(url: &mut url::Url, issuer: &str) {
    if trimmed(issuer) == "https://accounts.google.com" {
        url.query_pairs_mut()
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;
    const SERVER: &str = "https://gmailmcp.googleapis.com/mcp/v1";
    const REDIRECT: &str = "http://localhost/callback";
    const READ: &str = "https://www.googleapis.com/auth/gmail.labels.readonly";

    fn gmail() -> Discovered {
        Discovered {
            issuer: "https://accounts.google.com/".into(),
            scopes: vec!["https://mail.google.com/".into(), READ.into()],
            metadata: serde_json::from_value(json!({
                "issuer": "https://accounts.google.com",
                "authorization_endpoint": "https://accounts.google.com/o/oauth2/v2/auth",
                "token_endpoint": "https://oauth2.googleapis.com/token",
                "authorization_response_iss_parameter_supported": true,
                "token_endpoint_auth_methods_supported": ["client_secret_post", "client_secret_basic"],
                "code_challenge_methods_supported": ["plain", "S256"]
            })).unwrap(),
        }
    }

    fn input(setup: &Setup) -> serde_json::Value {
        json!({"server": setup.server, "issuer": setup.issuer, "authorization_endpoint": setup.authorization_endpoint,
            "token_endpoint": setup.token_endpoint, "redirect_uri": setup.redirect_uri, "scopes": [READ],
            "client_id": "fixture-id", "client_secret": "fixture-value"})
    }

    #[test]
    fn gmail_supports_a_read_only_offline_grant() {
        let found = gmail();
        super::super::validate_metadata(
            &found.metadata,
            &found.issuer,
            super::super::Reach { loopback: false },
        )
        .unwrap();
        let setup = Setup::new(&found, SERVER, REDIRECT, None).unwrap();
        assert!(setup.secret_supported && setup.secret_required && !setup.client_saved);
        let (_, _, scopes) = setup
            .select(serde_json::from_value(input(&setup)).unwrap(), None)
            .unwrap();
        assert_eq!(scopes, [READ]);
        let mut url = url::Url::parse(&setup.authorization_endpoint).unwrap();
        offline_access(&mut url, "https://accounts.google.com.example");
        assert!(url.query().is_none());
        offline_access(&mut url, &found.issuer);
        assert_eq!(url.query(), Some("access_type=offline&prompt=consent"));
    }

    #[test]
    fn displayed_destinations_use_the_ascii_host_used_for_requests() {
        let mut found = gmail();
        found.metadata.token_endpoint = "https://bücher.example/token".into();
        let setup = Setup::new(&found, SERVER, REDIRECT, None).unwrap();
        assert_eq!(setup.token_endpoint, "https://xn--bcher-kva.example/token");
    }

    #[test]
    fn provider_defaults_require_explicit_acknowledgment() {
        let mut found = gmail();
        found.scopes.clear();
        let setup = Setup::new(&found, SERVER, REDIRECT, None).unwrap();
        let mut request = input(&setup);
        request["scopes"] = json!([]);
        assert!(setup
            .select(serde_json::from_value(request.clone()).unwrap(), None)
            .is_err());
        request["accept_default_scopes"] = json!(true);
        assert!(setup
            .select(serde_json::from_value(request).unwrap(), None)
            .is_ok());
    }

    #[test]
    fn metadata_cannot_smuggle_extra_scopes() {
        let mut found = gmail();
        found.scopes.push("read write".into());
        assert!(Setup::new(&found, SERVER, REDIRECT, None).is_err());
        found.scopes.pop();
        found
            .metadata
            .authorization_endpoint
            .push_str("?%73cope=admin");
        assert!(Setup::new(&found, SERVER, REDIRECT, None).is_err());
    }

    #[test]
    fn public_clients_do_not_accept_secrets_or_unknown_fields() {
        let mut found = gmail();
        let methods = "token_endpoint_auth_methods_supported";
        found
            .metadata
            .additional_fields
            .insert(methods.into(), json!(["none"]));
        let setup = Setup::new(&found, SERVER, REDIRECT, None).unwrap();
        assert!(!setup.secret_required && !setup.secret_supported);
        let mut request = input(&setup);
        assert!(setup
            .select(serde_json::from_value(request.clone()).unwrap(), None)
            .is_err());
        request.as_object_mut().unwrap().remove("client_secret");
        assert!(setup
            .select(serde_json::from_value(request.clone()).unwrap(), None)
            .is_ok());
        request["extra"] = json!(true);
        assert!(serde_json::from_value::<ClientInput>(request).is_err());
        found
            .metadata
            .additional_fields
            .insert(methods.into(), json!(["private_key_jwt"]));
        assert!(Setup::new(&found, SERVER, REDIRECT, None).is_err());
    }

    proptest! {
        #[test]
        fn only_unique_advertised_scope_subsets_are_accepted(selected in prop::collection::vec(0u8..4, 0..5)) {
            let available = ["0".into(), "1".into(), "2".into()];
            let scopes: Vec<_> = selected.iter().map(u8::to_string).collect();
            let expected = !selected.is_empty() && selected.iter().enumerate().all(|(i,n)| *n < 3 && !selected[..i].contains(n));
            prop_assert_eq!(valid_selection(&available, &scopes), expected);
            prop_assert_eq!(valid_selection(&[], &scopes), selected.is_empty());
        }

        #[test]
        fn changed_bindings_never_accept_or_echo_credentials(suffix in "[a-z0-9]{1,20}") {
            let setup = Setup::new(&gmail(), SERVER, REDIRECT, None).unwrap();
            for field in ["server", "issuer", "authorization_endpoint", "token_endpoint", "redirect_uri"] {
                let mut request = input(&setup);
                request[field] = json!(format!("{}{suffix}",request[field].as_str().unwrap()));
                let result = setup.select(serde_json::from_value(request).unwrap(), None);
                prop_assert!(result.is_err_and(|msg| !msg.contains("fixture-value")));
            }
        }
    }
}

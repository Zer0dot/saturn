use serde::Deserialize;

/// A user-registered OpenAI-compatible provider from `GET /custom-providers`.
/// The key is never returned; `has_key` is the only signal one is stored.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub display_name: String,
    pub base_url: String,
    pub wire_protocol: String,
    pub has_key: bool,
    /// Set when an OAuth sign-in owns the row. Its own section manages it and
    /// the provider routes 409 on edits, so the generic list skips it.
    #[serde(default)]
    pub managed_by: Option<String>,
    #[serde(default)]
    pub models: Vec<CustomModel>,
    /// Latest discovery result; absent before discovery or on older Saturn.
    #[serde(default)]
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
    pub discovery: Option<CustomDiscovery>,
}

/// `POST /custom-providers/{id}/discover` result as listed per provider.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct CustomDiscovery {
    pub discovered_at: i64,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub new_models: Vec<String>,
    #[serde(default)]
    pub retired: Vec<String>,
}

/// `GET /provider-keys/{provider}/models`: a built-in provider's checklist.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct ProviderCatalog {
    #[serde(default)]
    pub discovered_at: Option<i64>,
    #[serde(default)]
    pub models: Vec<CatalogModel>,
}

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub listed: bool,
    #[serde(default)]
    pub new: bool,
    #[serde(default)]
    pub retired: bool,
}

/// A model attached to a custom provider. Its dispatch value is the genai name
/// `<wire_protocol>::<model_id>`, computed server-side.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CustomModel {
    pub id: String,
    pub model_id: String,
    pub display_label: String,
}

/// `POST /custom-providers/test`; a failure still permits manual model entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TestResult {
    pub ok: bool,
    #[serde(default)]
    pub models: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ListProvidersResponse {
    #[serde(default)]
    pub providers: Vec<CustomProvider>,
}

/// Mirrors `GET /auth/codex/status`. Absent route (404) = the runtime does
/// not offer the sign-in, so it never renders.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct CodexStatus {
    pub connected: bool,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub needs_relogin: bool,
    /// A login is parked on the runtime; the paste box stays offered.
    #[serde(default)]
    pub pending_login: bool,
    /// How the last sign-in ended; `None` when the runtime does not know.
    #[serde(default)]
    pub last_sign_in: Option<SignInOutcome>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignInOutcome {
    Succeeded,
    Declined,
    Failed,
}

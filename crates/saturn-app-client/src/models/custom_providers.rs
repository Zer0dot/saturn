use serde::Deserialize;

/// A user-registered OpenAI-compatible provider (OpenCode Zen/Go, OpenRouter, a
/// cloud Ollama, …). Mirrors Saturn's `GET /custom-providers` response. The key
/// is never returned — `has_key` is the only signal that one is stored.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CustomProvider {
    pub id: String,
    pub display_name: String,
    pub base_url: String,
    pub wire_protocol: String,
    pub has_key: bool,
    #[allow(dead_code)]
    pub created_at: i64,
    #[serde(default)]
    pub models: Vec<CustomModel>,
}

/// A model attached to a custom provider. Its dispatch value is the genai name
/// `<wire_protocol>::<model_id>`, computed server-side.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CustomModel {
    pub id: String,
    #[allow(dead_code)]
    pub provider_id: String,
    pub model_id: String,
    pub display_label: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub tier_hint: Option<String>,
    #[allow(dead_code)]
    pub created_at: i64,
}

/// Result of `POST /custom-providers/test` — a connection check that doubles as
/// model discovery. A non-200 / non-standard `/models` is reported, not fatal:
/// `ok = false` with `error` set still permits manual model entry.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TestResult {
    pub ok: bool,
    #[allow(dead_code)]
    pub status: Option<u16>,
    #[serde(default)]
    pub models: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ListProvidersResponse {
    #[serde(default)]
    pub providers: Vec<CustomProvider>,
}

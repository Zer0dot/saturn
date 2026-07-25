//! Application configuration with layered loading.
//!
//! Config is loaded from (in priority order):
//! 1. Defaults (code)
//! 2. Config file (saturn.toml)
//! 3. Environment variables (SATURN_*)
//! 4. CLI arguments (applied in main.rs)

mod auth;
mod model_context;
mod models;
mod sections;
mod tiers;

pub use auth::{
    build_client, build_service_target_resolver, normalize_base_url, resolve_byok_auth,
    resolve_dispatch_provider, resolve_required_byok_provider,
};
pub use model_context::{
    discovered_threshold, effective_context_config, ModelContextOverride, ModelContextOverrides,
    MIN_CONTEXT_TOKENS, RETAIN_PERCENT_RANGE,
};
pub use models::{
    build_models_overrides, model_supports_thinking_disable, overlay_custom_models,
    validate_model_config, BuiltinModel, ModelOverride, ModelOverridesMap, BUILTIN_MODELS,
    UNKNOWN_MODEL_VALUE_DETAIL,
};
pub use sections::*;
pub use tiers::{
    anthropic_needs_adaptive_shim, anthropic_wants_refusal_fallback, build_resolved_tiers,
    is_valid_reasoning_effort, parse_reasoning_effort, reasoning_effort_is_off, ResolvedTiers,
    ANTHROPIC_FALLBACK_BETA,
};

use serde::Deserialize;
use std::collections::HashMap;

/// Expand the session secret to the 64 bytes `cookie::Key::from` needs. Not a
/// KDF (input is a high-entropy operator secret) — the SHA-512 length match is
/// load-bearing: the edge derives the identical key, so both verify each
/// other's cookies. Sole derivation site for the runtime.
pub fn derive_session_key(secret: &str) -> axum_extra::extract::cookie::Key {
    use sha2::{Digest, Sha512};
    axum_extra::extract::cookie::Key::from(&Sha512::digest(secret.as_bytes()))
}

/// Top-level application configuration.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub dispatcher: DispatcherConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub uploads: UploadsConfig,
    #[serde(default)]
    pub session: SessionConfig,
    /// Hosted-tenant binding: owner identity + edge-transit proof secret.
    #[serde(default)]
    pub tenant: TenantConfig,
    #[serde(default)]
    pub credentials: CredentialsConfig,
    /// Custom model providers, keyed by CLI/config alias (e.g. "my-kimi", "local").
    #[serde(default)]
    pub models: HashMap<String, ModelConfig>,
    /// Model tier mappings (cheap/normal/powerful → model alias).
    #[serde(default)]
    pub tiers: TiersConfig,
    /// Per-agent workspace isolation.
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    /// GitHub OAuth App configuration.
    #[serde(default)]
    pub github: GithubConfig,
    /// MCP integration policy (command allowlist for `create_mcp_integration`).
    /// Catalog-driven `install_common_integration` bypasses the allowlist.
    #[serde(default)]
    pub mcp: McpConfig,
    /// Canvas-wide resource caps (e.g. max persistent agents); operator-tunable.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Procedural skills config: storage, metadata caps, file types, skill-scout.
    #[serde(default)]
    pub skills: SkillsConfig,
    /// Provider model-discovery endpoints (Anthropic Models API).
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    /// Optional durable log sink (rolling file next to the stdout logs).
    #[serde(default)]
    pub logging: LoggingConfig,
}

impl Config {
    /// Operator `protected_paths` + auto-derived SQLite DB/WAL/SHM/journal paths
    /// (always on; in-memory DB URIs skip it). `PathBuf::starts_with` matches
    /// whole components, so sidecars are enumerated explicitly, not prefix-matched.
    pub fn protected_paths_resolved(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.tools.protected_paths.len() + 3);
        let db_path = &self.database.path;
        // Anchored match only, so `/tmp/foo:memory:bar.db` isn't misdetected.
        let is_in_memory = db_path == ":memory:"
            || db_path.starts_with(":memory:?")
            || db_path.starts_with("file::memory:")
            || db_path.contains("?mode=memory")
            || db_path.contains("&mode=memory");
        if !is_in_memory {
            out.push(db_path.clone());
            out.push(format!("{}-wal", db_path));
            out.push(format!("{}-shm", db_path));
            // Journal can appear transiently under WAL (conversion, crash recovery).
            out.push(format!("{}-journal", db_path));
            // Staged canvas-import file; protects against an agent planting a malicious DB.
            out.push(format!("{}.import", db_path));
        }
        out.extend(self.tools.protected_paths.iter().cloned());
        out
    }

    /// Validates every `[models.*]` entry; built-ins are trusted, skipped.
    pub fn validate_models(&self) -> Result<(), String> {
        for (alias, mc) in &self.models {
            validate_model_config(alias, mc)?;
        }
        Ok(())
    }

    pub fn workspace_root_if_enabled(&self) -> Option<&str> {
        if self.workspace.enabled {
            Some(&self.workspace.root)
        } else {
            None
        }
    }
}

impl Config {
    /// Loads defaults, then saturn.toml, then SATURN_* env vars (double
    /// underscore nests fields, e.g. SATURN_DATABASE__PATH -> database.path).
    pub fn load() -> Result<Self, config::ConfigError> {
        config::Config::builder()
            .add_source(config::File::with_name("saturn").required(false))
            .add_source(
                config::Environment::with_prefix("SATURN")
                    .prefix_separator("_")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?
            .try_deserialize()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_populates_web_search_per_provider_key() {
        // SAFETY: env vars require single-threaded test execution.
        unsafe {
            std::env::set_var("SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY", "tvly-test-key");
            std::env::set_var("SATURN_TOOLS__WEB_SEARCH__KEYS__EXA", "exa-test-key");
        }
        let config = Config::load().expect("Config::load() should succeed");
        unsafe {
            std::env::remove_var("SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY");
            std::env::remove_var("SATURN_TOOLS__WEB_SEARCH__KEYS__EXA");
        }

        assert_eq!(
            config
                .tools
                .web_search
                .keys
                .get("tavily")
                .map(String::as_str),
            Some("tvly-test-key"),
        );
        assert_eq!(
            config.tools.web_search.keys.get("exa").map(String::as_str),
            Some("exa-test-key"),
        );
    }

    #[test]
    fn env_var_populates_workspace_mounts_note() {
        let note = "Host dirs mounted at /data/workspace/docs (read-only).";
        // SAFETY: env vars require single-threaded test execution.
        unsafe {
            std::env::set_var("SATURN_WORKSPACE__MOUNTS_NOTE", note);
        }
        let config = Config::load().expect("Config::load() should succeed");
        unsafe {
            std::env::remove_var("SATURN_WORKSPACE__MOUNTS_NOTE");
        }
        assert_eq!(config.workspace.mounts_note.as_deref(), Some(note));
    }

    #[test]
    fn workspace_mounts_note_defaults_none() {
        assert!(WorkspaceConfig::default().mounts_note.is_none());
    }

    #[test]
    fn resolved_key_picks_active_provider() {
        let mut cfg = WebSearchConfig {
            provider: "exa".into(),
            ..Default::default()
        };
        cfg.keys.insert("tavily".into(), "tvly".into());
        cfg.keys.insert("exa".into(), "exa".into());
        assert_eq!(cfg.resolved_key(), Some("exa"));
    }

    #[test]
    fn resolved_key_returns_none_when_active_provider_has_no_key() {
        let mut cfg = WebSearchConfig {
            provider: "exa".into(),
            ..Default::default()
        };
        cfg.keys.insert("tavily".into(), "tvly".into());
        assert_eq!(cfg.resolved_key(), None);
    }
}

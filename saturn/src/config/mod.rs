//! Application configuration with layered loading.
//!
//! Config is loaded from (in priority order):
//! 1. Defaults (code)
//! 2. Config file (saturn.toml)
//! 3. Environment variables (SATURN_*)
//! 4. CLI arguments (applied in main.rs)

mod auth;
mod models;
mod sections;
mod tiers;

pub use auth::{
    build_client, build_service_target_resolver, normalize_base_url, resolve_byok_auth,
    resolve_dispatch_provider, resolve_required_byok_provider,
};
pub use models::{
    build_models_overrides, model_supports_thinking_disable, overlay_custom_models,
    validate_model_config, BuiltinModel, ModelOverride, ModelOverridesMap, BUILTIN_MODELS,
    UNKNOWN_MODEL_VALUE_DETAIL,
};
pub use sections::*;
pub use tiers::{
    build_resolved_tiers, is_valid_reasoning_effort, parse_reasoning_effort,
    reasoning_effort_is_off, ResolvedTiers,
};

use serde::Deserialize;
use std::collections::HashMap;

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
    #[serde(default)]
    pub credentials: CredentialsConfig,
    /// Custom model provider definitions.
    /// Key is the alias used on CLI / in config (e.g., "kimi", "local").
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
    /// Hard caps on canvas-wide resource usage (e.g. total live persistent
    /// agents). Safety rails — operator can disable the gate
    /// entirely or tune the ceiling.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Procedural skills (Claude-Skills-compatible). Storage root, metadata
    /// caps, file-type allowlist, and the skill-scout sub-config.
    #[serde(default)]
    pub skills: SkillsConfig,
}

impl Config {
    /// Operator-configured `protected_paths`, plus auto-derived entries for
    /// the SQLite database file and its WAL/SHM sidecars. The DB is always
    /// included (no opt-out); operator entries are merged on top. In-memory
    /// database URIs (`:memory:`, `?mode=memory`, `file::memory:`) skip
    /// derivation since there's no file to protect.
    ///
    /// Component-based `PathBuf::starts_with` matching means siblings don't
    /// match each other (`saturn.db` does NOT cover `saturn.db-wal`), so all three
    /// sidecar filenames are enumerated explicitly.
    pub fn protected_paths_resolved(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.tools.protected_paths.len() + 3);
        let db_path = &self.database.path;
        // SQLite in-memory URIs come in several shapes (`:memory:`,
        // `file::memory:?cache=shared`, `sqlite::memory:?cache=shared`,
        // `file:foo?mode=memory&cache=shared`). Either token is sufficient
        // to identify an in-memory DB with no on-disk file to protect.
        // Tightened in-memory check: the literal `:memory:` token, anchored
        // forms (`:memory:?...`, `file::memory:...`), or the `mode=memory`
        // query parameter in a URI. Avoids over-matching pathological
        // operator paths like `/tmp/foo:memory:bar.db` that would (lazily)
        // skip derivation and leave a real on-disk DB unprotected.
        let is_in_memory = db_path == ":memory:"
            || db_path.starts_with(":memory:?")
            || db_path.starts_with("file::memory:")
            || db_path.contains("?mode=memory")
            || db_path.contains("&mode=memory");
        if !is_in_memory {
            out.push(db_path.clone());
            out.push(format!("{}-wal", db_path));
            out.push(format!("{}-shm", db_path));
            // Rollback-mode journal — not normally present under WAL but
            // can appear transiently during WAL conversion, hot-journal
            // crash recovery, or when migration tooling opens the DB
            // outside the pool. Cheap to enumerate; closes a defense-in-
            // depth gap surfaced by the post-ship review.
            out.push(format!("{}-journal", db_path));
            // Staged canvas-import file: consumed at the next boot (swapped in
            // before the pool opens). Protect it so an agent can't plant a
            // malicious DB that would be loaded as the canvas on restart.
            out.push(format!("{}.import", db_path));
        }
        out.extend(self.tools.protected_paths.iter().cloned());
        out
    }

    /// Validate every `[models.*]` entry's field constraints. Called at
    /// startup; returns the first error encountered. Built-in aliases are
    /// not validated (they're trusted, compiled-in literals).
    pub fn validate_models(&self) -> Result<(), String> {
        for (alias, mc) in &self.models {
            validate_model_config(alias, mc)?;
        }
        Ok(())
    }

    /// Returns the workspace root if workspace isolation is enabled, None otherwise.
    pub fn workspace_root_if_enabled(&self) -> Option<&str> {
        if self.workspace.enabled {
            Some(&self.workspace.root)
        } else {
            None
        }
    }
}

// =============================================================================
// Config loading
// =============================================================================

impl Config {
    /// Load configuration from file and environment.
    ///
    /// Sources (in priority order):
    /// 1. Defaults
    /// 2. saturn.toml (if exists)
    /// 3. Environment variables with SATURN_ prefix
    ///
    /// Environment variable mapping:
    /// - SATURN_DATABASE__PATH -> database.path
    /// - SATURN_DISPATCHER__DEFAULT_MODEL -> dispatcher.default_model
    /// - etc.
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
        // SAFETY: test runs single-threaded via `cargo test -- --test-threads=1` or isolation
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

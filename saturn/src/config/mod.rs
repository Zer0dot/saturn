//! Layered application configuration: code defaults < `saturn.toml` <
//! `SATURN_*` env vars < CLI arguments (applied in `main.rs`).

mod auth;
mod model_context;
mod models;
mod sections;
mod tiers;

pub use auth::{
    build_client, build_service_target_resolver, normalize_base_url, resolve_byok_auth,
    resolve_dispatch_provider, resolve_missing_byok_provider, resolve_required_byok_provider,
};
pub use model_context::{
    alternate_model_spelling, both_spellings, context_override_for, discovered_threshold,
    effective_context_config, is_claude_model, seeded_threshold, ModelContextOverride,
    ModelContextOverrides, MAX_OUTPUT_TOKENS_OVERRIDE, MIN_CONTEXT_TOKENS, RETAIN_PERCENT_RANGE,
};
pub use models::{
    build_models_overrides, builtin_context_window, builtin_max_output_tokens,
    model_supports_thinking_disable, model_wants_deepseek_reasoning_echo, overlay_custom_models,
    validate_model_config, BuiltinModel, MediaInputs, ModelLimits, ModelOverride,
    ModelOverridesMap, BUILTIN_MODELS, UNKNOWN_MODEL_VALUE_DETAIL,
};
pub use sections::*;
pub use tiers::{
    anthropic_legacy_thinking_budget, anthropic_needs_adaptive_shim,
    anthropic_wants_refusal_fallback, build_resolved_tiers, is_valid_reasoning_effort,
    middle_reasoning_effort, model_reasoning_efforts, normalize_tier_effort,
    parse_reasoning_effort, reasoning_effort_is_off, ResolvedTiers, TierEfforts,
    ANTHROPIC_FALLBACK_BETA, REASONING_EFFORTS,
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
    #[cfg(feature = "hosted")]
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
    #[serde(default)]
    pub workspace: WorkspaceConfig,
    #[serde(default)]
    pub github: GithubConfig,
    /// MCP integration policy (command allowlist for `create_mcp_integration`).
    /// Catalog-driven `install_common_integration` bypasses the allowlist.
    #[serde(default)]
    pub mcp: McpConfig,
    /// Canvas-wide resource caps (e.g. max persistent agents); operator-tunable.
    #[serde(default)]
    pub limits: LimitsConfig,
    /// Self-host-only surfaces; the launcher turns these on.
    #[serde(default)]
    pub selfhost: SelfhostConfig,
    /// Procedural skills config: storage, metadata caps, file types, skill-scout.
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    /// Optional durable log sink (rolling file next to the stdout logs).
    #[serde(default)]
    pub logging: LoggingConfig,
    /// Per-canvas data root from which unset paths derive.
    #[serde(default)]
    pub paths: PathsConfig,
}

impl Config {
    pub fn canvas_import_upload_limit(&self) -> usize {
        self.database.import_max_bytes.unwrap_or(
            if self.selfhost.native || self.selfhost.managed_vm {
                2 * 1024 * 1024 * 1024
            } else {
                512 * 1024 * 1024
            },
        )
    }

    pub(crate) fn canvas_import_expanded_limit(&self) -> u64 {
        self.database.import_max_expanded_bytes.unwrap_or({
            if self.selfhost.native || self.selfhost.managed_vm {
                25 * 1024 * 1024 * 1024
            } else {
                self.canvas_import_upload_limit() as u64
            }
        })
    }

    /// Operator `protected_paths` + auto-derived SQLite DB/WAL/SHM/journal paths
    /// (always on; in-memory DB URIs skip it). `PathBuf::starts_with` matches
    /// whole components, so sidecars are enumerated explicitly, not prefix-matched.
    pub fn protected_paths_resolved(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.tools.protected_paths.len() + 3);
        let db_path = &self.database.path;
        let is_in_memory = self.database_is_in_memory();
        if let Some(us) = self.user_store_path() {
            for suffix in ["", "-wal", "-shm", "-journal", ".import"] {
                out.push(format!("{us}{suffix}"));
            }
        }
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

    fn database_is_in_memory(&self) -> bool {
        let db_path = &self.database.path;
        // Anchored match only, so `/tmp/foo:memory:bar.db` isn't misdetected.
        db_path == ":memory:"
            || db_path.starts_with(":memory:?")
            || db_path.starts_with("file::memory:")
            || db_path.contains("?mode=memory")
            || db_path.contains("&mode=memory")
    }

    /// Resolved user-store file: `[paths] user_store`, else `user.db` beside
    /// `database.path`. `None` only for an in-memory database with no explicit
    /// store (tests) — that runtime keeps everything in its one database.
    pub fn user_store_path(&self) -> Option<String> {
        if let Some(path) = self.paths.user_store.as_deref().filter(|p| !p.is_empty()) {
            return Some(path.to_string());
        }
        if self.database_is_in_memory() {
            return None;
        }
        let db = std::path::Path::new(&self.database.path);
        Some(db.with_file_name("user.db").to_string_lossy().into_owned())
    }

    /// Validates every `[models.*]` entry; built-ins are trusted, skipped.
    pub fn validate_models(&self) -> Result<(), String> {
        for (alias, mc) in &self.models {
            validate_model_config(alias, mc)?;
        }
        Ok(())
    }

    /// Validates PATH entries before any target process can consume them.
    pub fn validate_bash(&self) -> Result<(), String> {
        for (index, entry) in self.tools.bash.user_path_additions.iter().enumerate() {
            validate_user_path_addition(entry).map_err(|reason| {
                format!("tools.bash.user_path_additions[{index}] '{entry}': {reason}")
            })?;
        }
        Ok(())
    }
}

fn validate_user_path_addition(entry: &str) -> Result<(), &'static str> {
    if entry.trim().is_empty() {
        return Err("must not be empty");
    }
    let path = std::path::Path::new(entry);
    if path.is_absolute() {
        return Err("must be relative to the target HOME");
    }
    if entry.split('/').any(str::is_empty) {
        return Err("must not contain empty path components");
    }
    if path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("must not contain parent traversal");
    }
    if entry.contains(':') {
        return Err("must be a single PATH entry");
    }
    if entry.chars().any(|ch| {
        matches!(
            ch,
            '~' | '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '\\'
        )
    }) {
        return Err("must not contain shell expansion syntax");
    }
    if entry.chars().any(char::is_control) {
        return Err("must not contain control characters");
    }
    Ok(())
}

impl Config {
    /// Loads defaults, then saturn.toml, then SATURN_* env vars (double
    /// underscore nests fields, e.g. SATURN_DATABASE__PATH -> database.path).
    ///
    /// `paths.data_root` (R) supplies lower-priority defaults for every
    /// per-canvas path, so explicit settings still win; unset R leaves every
    /// default untouched.
    pub fn load() -> Result<Self, config::ConfigError> {
        Self::load_from(|| {
            config::Config::builder()
                .add_source(config::File::with_name("saturn").required(false))
                .add_source(
                    config::Environment::with_prefix("SATURN")
                        .prefix_separator("_")
                        .separator("__")
                        .try_parsing(true),
                )
        })
    }

    /// `load` over caller-supplied sources (built twice when a data root is set).
    fn load_from(
        sources: impl Fn() -> config::ConfigBuilder<config::builder::DefaultState>,
    ) -> Result<Self, config::ConfigError> {
        let first = sources().build()?;
        let root = match first.get::<Option<String>>("paths.data_root") {
            Ok(root) => root,
            Err(config::ConfigError::NotFound(_)) => None,
            Err(e) => return Err(e),
        };
        let mut loaded: Self = match root {
            None => first.try_deserialize()?,
            Some(root) => {
                let mut builder = sources();
                for (key, value) in data_root_defaults(&root)
                    .map_err(|e| config::ConfigError::Message(e.to_string()))?
                {
                    builder = builder.set_default(key, value)?;
                }
                builder.build()?.try_deserialize()?
            }
        };
        loaded.skills.canvas_id = loaded.paths.canvas_id.clone();
        loaded.github.canvas_id = loaded.paths.canvas_id.clone();
        loaded.mcp.native = loaded.selfhost.native;
        loaded.mcp.uploads_dir = Some(loaded.uploads.dir.clone());
        Ok(loaded)
    }
}

/// Move secrets out of `selfhost.secrets_file` into the config and delete the
/// file. Keys match the launcher's `secrets.env`; unknown lines are ignored.
pub fn take_secrets_file(config: &mut Config) -> Result<(), String> {
    let Some(path) = config.selfhost.secrets_file.take() else {
        return Ok(());
    };
    let body = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read selfhost.secrets_file {path}: {e}"))?;
    std::fs::remove_file(&path)
        .map_err(|e| format!("cannot remove selfhost.secrets_file {path}: {e}"))?;
    for line in body.lines() {
        match line.trim().split_once('=') {
            Some(("SATURN_SESSION__SECRET", v)) => config.session.secret = Some(v.into()),
            Some(("SATURN_CREDENTIALS__KEY", v)) => config.credentials.key = Some(v.into()),
            Some(("SATURN_SELFHOST__OPERATOR_TOKEN", v)) => {
                config.selfhost.operator_token = Some(v.into())
            }
            _ => {}
        }
    }
    Ok(())
}

/// Per-canvas path defaults under data root `root`; mirrors the hosted and
/// self-host guest layout (`/data` reproduces it exactly).
pub fn data_root_defaults(root: &str) -> Result<[(&'static str, String); 8], &'static str> {
    let root = root.trim_end_matches('/');
    if !root.starts_with('/')
        || root.split('/').any(|seg| seg == "." || seg == "..")
        || root.contains("//")
    {
        return Err("[paths] data_root must be a normalized absolute path");
    }
    Ok([
        ("database.path", format!("{root}/state/saturn.db")),
        ("database.viz_path", format!("{root}/state/viz.db")),
        ("uploads.dir", format!("{root}/uploads")),
        ("skills.dir", format!("{root}/skills")),
        ("workspace.root", format!("{root}/workspace")),
        ("tools.bash.working_dir", format!("{root}/workspace")),
        ("tools.bash.home", format!("{root}/workspace")),
        ("logging.dir", format!("{root}/state/logs")),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_toml(toml: &'static str) -> Result<Config, config::ConfigError> {
        Config::load_from(|| {
            config::Config::builder()
                .add_source(config::File::from_str(toml, config::FileFormat::Toml))
        })
    }

    #[test]
    fn unset_data_root_keeps_every_path_default() {
        let config = load_toml("").unwrap();
        let default = Config::default();
        assert_eq!(config.database.path, default.database.path);
        assert_eq!(config.database.viz_path, default.database.viz_path);
        assert_eq!(config.uploads.dir, default.uploads.dir);
        assert_eq!(config.skills.dir, default.skills.dir);
        assert_eq!(config.workspace.root, default.workspace.root);
        assert_eq!(
            config.tools.bash.working_dir,
            default.tools.bash.working_dir
        );
        assert_eq!(config.tools.bash.home, None);
        assert_eq!(config.logging.dir, None);
        assert_eq!(config.api.path_prefix, "");
        assert_eq!(config.api.api_base(), "/api/v1");
    }

    #[test]
    fn canvas_import_defaults_separate_selfhost_expansion_from_uploads() {
        const MIB: u64 = 1024 * 1024;
        for (toml, compressed_mib, expanded_mib) in [
            ("", 512, 512),
            ("[selfhost]\nmanaged_vm = true", 2048, 25 * 1024),
            ("[selfhost]\nnative = true", 2048, 25 * 1024),
        ] {
            let config = load_toml(toml).unwrap();
            assert_eq!(
                config.canvas_import_upload_limit() as u64,
                compressed_mib * MIB
            );
            assert_eq!(config.canvas_import_expanded_limit(), expanded_mib * MIB);
        }
    }

    #[test]
    fn canvas_import_limits_can_be_set_independently() {
        let toml = "[database]\nimport_max_bytes = 536870912\n";
        let config = load_toml(toml).unwrap();
        assert_eq!(config.canvas_import_upload_limit(), 512 * 1024 * 1024);
        assert_eq!(config.canvas_import_expanded_limit(), 512 * 1024 * 1024);
        let config =
            load_toml("[database]\nimport_max_bytes = 536870912\n[selfhost]\nnative = true")
                .unwrap();
        assert_eq!(config.canvas_import_upload_limit(), 512 * 1024 * 1024);
        assert_eq!(
            config.canvas_import_expanded_limit(),
            25 * 1024 * 1024 * 1024
        );
        let config = load_toml(
            "[database]\nimport_max_bytes = 2048\nimport_max_expanded_bytes = 4096\n[selfhost]\nnative = true",
        )
        .unwrap();
        assert_eq!(config.canvas_import_upload_limit(), 2048);
        assert_eq!(config.canvas_import_expanded_limit(), 4096);
    }

    #[test]
    fn data_root_derives_paths_and_explicit_settings_win() {
        let config = load_toml(
            "[paths]\ndata_root = \"/data/canvases/work/\"\n[skills]\ndir = \"/data/skills\"\n",
        )
        .unwrap();
        let root = "/data/canvases/work";
        assert_eq!(config.database.path, format!("{root}/state/saturn.db"));
        assert_eq!(
            config.database.viz_path.as_deref(),
            Some(&*format!("{root}/state/viz.db"))
        );
        assert_eq!(config.uploads.dir, format!("{root}/uploads"));
        assert_eq!(config.skills.dir, "/data/skills");
        assert_eq!(config.workspace.root, format!("{root}/workspace"));
        assert_eq!(
            config.tools.bash.working_dir.as_deref(),
            Some(&*format!("{root}/workspace"))
        );
        assert_eq!(
            config.tools.bash.home.as_deref(),
            Some(&*format!("{root}/workspace"))
        );
        assert_eq!(
            config.logging.dir.as_deref(),
            Some(&*format!("{root}/state/logs"))
        );
    }

    #[test]
    fn data_root_must_be_normalized_absolute() {
        for bad in ["data", "/data/../etc", "/data//x", "/data/./x", ""] {
            assert!(data_root_defaults(bad).is_err(), "{bad:?}");
        }
        assert!(load_toml("[paths]\ndata_root = \"rel\"\n").is_err());
        assert_eq!(
            data_root_defaults("/data").unwrap()[0].1,
            "/data/state/saturn.db"
        );
    }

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
    fn bash_user_path_additions_default_empty_and_accept_safe_entries() {
        let mut config = Config::default();
        assert!(config.tools.bash.user_path_additions.is_empty());
        config.tools.bash.user_path_additions = vec![".cargo/bin".into(), ".local/bin".into()];
        config.validate_bash().expect("safe HOME-relative paths");
    }

    #[test]
    fn bash_user_path_additions_reject_unsafe_entries() {
        for entry in [
            "",
            "   ",
            "/usr/bin",
            "../bin",
            "tools/../bin",
            "tools//bin",
            "tools/bin/",
            "~/bin",
            "$HOME/bin",
            "${HOME}/bin",
            "$(echo bin)",
            "`echo bin`",
            "bin:*",
            "bin\\tool",
        ] {
            let mut config = Config::default();
            config.tools.bash.user_path_additions = vec![entry.into()];
            let error = config
                .validate_bash()
                .expect_err("unsafe PATH addition must be rejected");
            assert!(error.contains(entry), "error omitted {entry:?}: {error}");
        }
    }

    #[tokio::test]
    async fn shipped_native_template_starts_the_native_domain() {
        let rendered: &'static str = Box::leak(
            format!(
                "{}\n[workspace]\nenabled = true\nmount_dirs = []\n\
                 [selfhost]\nnative = true\noperator_token = \"{}\"\n",
                include_str!("../../saturn.native.toml"),
                "a".repeat(64)
            )
            .into_boxed_str(),
        );
        let config = load_toml(rendered).unwrap();
        assert_eq!(config.api.host, "127.0.0.1");
        assert!(config.workspace.enabled);
        assert!(config.tools.bash.user.is_none() && config.tools.bash.home.is_none());
        let domain = crate::tools::agent_ns::resolve_exec_domain(&config, false).await;
        assert!(
            matches!(domain, Ok(crate::tools::agent_ns::ExecDomain::Native)),
            "{domain:?}"
        );
    }

    #[test]
    fn secrets_file_is_consumed_into_config_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets");
        std::fs::write(
            &path,
            "SATURN_SESSION__SECRET=sess\nSATURN_CREDENTIALS__KEY=cred\n\
             SATURN_SELFHOST__OPERATOR_TOKEN=op\nOTHER=x\n",
        )
        .unwrap();
        let mut config = Config::default();
        config.selfhost.secrets_file = Some(path.to_str().unwrap().into());
        take_secrets_file(&mut config).unwrap();
        assert_eq!(config.session.secret.as_deref(), Some("sess"));
        assert_eq!(config.credentials.key.as_deref(), Some("cred"));
        assert_eq!(config.selfhost.operator_token.as_deref(), Some("op"));
        assert!(config.selfhost.secrets_file.is_none());
        assert!(!path.exists(), "the secrets file must not outlive startup");

        config.selfhost.secrets_file = Some(path.to_str().unwrap().into());
        assert!(
            take_secrets_file(&mut config).is_err(),
            "missing file fails closed"
        );
    }
}

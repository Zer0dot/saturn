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
pub(crate) use auth::{resolve_destination, Destination};
pub use model_context::{
    alternate_model_spelling, both_spellings, context_override_for, discovered_threshold,
    effective_context_config, is_claude_model, ModelContextOverride, ModelContextOverrides,
    MAX_OUTPUT_TOKENS_OVERRIDE, MIN_CONTEXT_TOKENS, RETAIN_PERCENT_RANGE,
};
pub(crate) use models::openai_key_name;
pub use models::{
    build_models_overrides, builtin_context_window, builtin_max_output_tokens,
    model_supports_thinking_disable, model_wants_deepseek_reasoning_echo, overlay_custom_models,
    validate_model_config, BuiltinModel, MediaInputs, ModelOverride, ModelOverridesMap,
    BUILTIN_MODELS, UNKNOWN_MODEL_VALUE_DETAIL,
};
pub use sections::*;
pub use tiers::{
    anthropic_legacy_thinking_budget, anthropic_needs_adaptive_shim,
    anthropic_wants_refusal_fallback, build_resolved_tiers, is_valid_reasoning_effort,
    middle_reasoning_effort, model_reasoning_efforts, normalize_tier_effort,
    parse_reasoning_effort, reasoning_effort_is_off, ResolvedTiers, TierEfforts,
    ANTHROPIC_FALLBACK_BETA, REASONING_EFFORTS,
};
pub(crate) use tiers::{closest_effort, openai_responses_efforts, uses_openai_responses};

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
#[serde(default)]
pub struct Config {
    pub database: DatabaseConfig,
    pub dispatcher: DispatcherConfig,
    pub tools: ToolsConfig,
    pub context: ContextConfig,
    pub api: ApiConfig,
    pub uploads: UploadsConfig,
    pub session: SessionConfig,
    #[cfg(feature = "hosted")]
    pub tenant: TenantConfig,
    pub credentials: CredentialsConfig,
    /// Custom model providers, keyed by CLI/config alias (e.g. "my-kimi", "local").
    pub models: HashMap<String, ModelConfig>,
    pub tiers: TiersConfig,
    pub workspace: WorkspaceConfig,
    pub github: GithubConfig,
    pub mcp: McpConfig,
    pub limits: LimitsConfig,
    pub selfhost: SelfhostConfig,
    pub skills: SkillsConfig,
    pub discovery: DiscoveryConfig,
    pub logging: LoggingConfig,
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

    /// Operator `protected_paths` + the user store and DB with their sidecars
    /// (in-memory DBs skip it). `PathBuf::starts_with` matches whole
    /// components, so sidecars are enumerated, not prefix-matched.
    pub fn protected_paths_resolved(&self) -> Vec<String> {
        let db = (!self.database_is_in_memory()).then(|| self.database.path.clone());
        let mut out = Vec::new();
        for base in [self.user_store_path(), db].into_iter().flatten() {
            // `-journal` appears transiently under WAL; `.import` is a staged
            // import an agent must not be able to plant.
            for suffix in ["", "-wal", "-shm", "-journal", ".import"] {
                out.push(format!("{base}{suffix}"));
            }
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
fn data_root_defaults(root: &str) -> Result<[(&'static str, String); 8], &'static str> {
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
        assert!(config.workspace.mounts_note.is_none());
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
    fn env_vars_populate_nested_maps_and_options() {
        let note = "Host dirs mounted at /data/workspace/docs (read-only).";
        let vars = [
            ("SATURN_TOOLS__WEB_SEARCH__KEYS__TAVILY", "tvly-test-key"),
            ("SATURN_TOOLS__WEB_SEARCH__KEYS__EXA", "exa-test-key"),
            ("SATURN_WORKSPACE__MOUNTS_NOTE", note),
        ];
        // SAFETY: no other test sets or reads these variables.
        unsafe { vars.iter().for_each(|(k, v)| std::env::set_var(k, v)) };
        let config = Config::load().expect("Config::load() should succeed");
        unsafe { vars.iter().for_each(|(k, _)| std::env::remove_var(k)) };
        let keys = &config.tools.web_search.keys;
        assert_eq!(
            keys.get("tavily").map(String::as_str),
            Some("tvly-test-key")
        );
        assert_eq!(keys.get("exa").map(String::as_str), Some("exa-test-key"));
        assert_eq!(config.workspace.mounts_note.as_deref(), Some(note));
    }

    #[test]
    fn a_partial_section_keeps_the_default_of_every_unset_key() {
        let config = load_toml(
            "[tools]\nmax_tool_rounds = 7\n[tools.bash]\nyield_ms = 1\n\
             [context]\nmax_tokens = 9\n[github]\napp_id = \"1\"\n",
        )
        .unwrap();
        let tools = ToolsConfig {
            max_tool_rounds: 7,
            bash: BashConfig {
                yield_ms: 1,
                ..BashConfig::default()
            },
            ..ToolsConfig::default()
        };
        assert_eq!(format!("{:?}", config.tools), format!("{tools:?}"));
        assert_eq!(
            config.context,
            ContextConfig {
                max_tokens: 9,
                ..ContextConfig::default()
            }
        );
        assert_eq!(config.github.api_base, "https://api.github.com");
        assert_eq!(config.github.canvas_id, "default");
    }

    #[test]
    fn built_in_defaults_keep_their_values() {
        let config = load_toml("").unwrap();
        let (tools, bash) = (&config.tools, &config.tools.bash);
        for (key, got, want) in [
            ("yield_ms", bash.yield_ms, 20_000),
            ("max_sessions", bash.max_sessions as u64, 64),
            ("default_timeout_ms", bash.default_timeout_ms, 900_000),
            ("max_timeout_ms", bash.max_timeout_ms, 900_000),
            ("reap_secs", bash.idle_process_reap_secs, 1800),
            ("max_lines", tools.read_file.max_lines as u64, 2000),
            (
                "max_binary_read_bytes",
                tools.read_file.max_binary_read_bytes as u64,
                10_485_760,
            ),
            ("web_max_results", tools.web_search.max_results as u64, 5),
            ("web_timeout_ms", tools.web_search.timeout_ms, 30_000),
            ("ping_secs", tools.callback_ping_interval_secs, 30),
            ("max_tool_rounds", tools.max_tool_rounds.into(), 100),
            (
                "same_target_cap",
                tools.max_same_target_send_messages_per_turn.into(),
                3,
            ),
            ("failed_call_cap", tools.failed_call_repeat_cap.into(), 3),
            ("scout_turns", tools.scout_interval_turns.into(), 10),
            ("search_limit", tools.search_default_limit as u64, 10),
            ("busy_timeout_secs", config.database.busy_timeout_secs, 30),
            ("poll_ms", config.dispatcher.poll_interval_ms, 500),
            ("concurrent", config.dispatcher.max_concurrent as u64, 5),
            ("idle_secs", config.dispatcher.idle_timeout_secs, 60),
            ("agents", config.limits.max_persistent_agents as u64, 50),
            ("skill_bytes", config.skills.max_skill_size_bytes, 1_048_576),
            ("skill_timeout_secs", config.skills.sync_timeout_secs, 3600),
            ("skill_poll_ms", config.skills.sync_poll_interval_ms, 500),
            (
                "skill_scout_turns",
                config.skills.scout.interval_turns.into(),
                10,
            ),
            (
                "skill_detach_secs",
                config.skills.scout.detach_min_age_secs,
                3600,
            ),
            (
                "upload_bytes",
                config.uploads.max_file_size_bytes as u64,
                10_485_760,
            ),
            ("port", config.api.port.into(), 3000),
            ("max_tokens", config.context.max_tokens as u64, 200_000),
            (
                "compact_threshold",
                config.context.compact_threshold as u64,
                136_000,
            ),
            (
                "compact_tail",
                config.context.compact_tail_tokens as u64,
                30_000,
            ),
        ] {
            assert_eq!(got, want, "{key}");
        }
        for (key, got, want) in [
            ("host", &config.api.host, "127.0.0.1"),
            ("database", &config.database.path, "data/saturn.db"),
            ("uploads", &config.uploads.dir, "data/uploads"),
            ("skills", &config.skills.dir, "data/skills"),
            ("workspace", &config.workspace.root, "/workspace"),
            ("default_model", &config.dispatcher.default_model, "normal"),
            ("cheap", &config.tiers.cheap, "claude-haiku-4-5"),
            ("normal", &config.tiers.normal, "kimi-k2.6"),
            ("powerful", &config.tiers.powerful, "claude-opus-4-8"),
        ] {
            assert_eq!(got, want, "{key}");
        }
        assert!(config.uploads.enabled && config.skills.enabled && config.limits.enabled);
        assert!(config.skills.scout.enabled && bash.rtk.enabled);
        assert!(!config.workspace.enabled && !tools.sandbox.enabled);
        assert_eq!(
            config.mcp.command_allowlist,
            ["/usr/bin/npx", "/usr/local/bin/uvx"]
        );
        assert_eq!(
            config.skills.allowed_file_extensions,
            ["md", "txt", "json", "yaml", "yml"]
        );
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

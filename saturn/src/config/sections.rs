//! Per-subsystem configuration sections embedded in [`Config`](super::Config).
//! Every section is `#[serde(default)]`: a missing key takes its `Default`.

use crate::provider_keys::ProviderName;
use serde::Deserialize;
use std::collections::HashMap;

/// Custom model provider definition.
#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    /// genai adapter prefix: "openai", "ollama", "anthropic", "gemini", "groq", etc.
    pub adapter: String,
    /// Model name as the provider knows it (e.g., "kimi-k2.6", "llama3:70b").
    pub model_name: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Env var holding the API key; mutually exclusive with `byok_provider`.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// BYOK slot this alias dispatches against instead of the adapter's.
    #[serde(default)]
    pub byok_provider: Option<ProviderName>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    /// Relative or absolute SQLite filesystem path; no disk SQLite URIs.
    pub path: String,
    pub busy_timeout_secs: u64,
    pub max_connections: u32,
    /// Visualizer SQLite file, opaque to the runtime; bundled on export/import.
    pub viz_path: Option<String>,
    /// Override the deployment default compressed canvas-import limit (bytes).
    pub import_max_bytes: Option<usize>,
    /// Expanded tar limit; unset: 25 GiB self-host, else `import_max_bytes`.
    pub import_max_expanded_bytes: Option<u64>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            path: "data/saturn.db".into(),
            busy_timeout_secs: 30,
            max_connections: max_connections_for(cores),
            viz_path: None,
            import_max_bytes: None,
            import_max_expanded_bytes: None,
        }
    }
}

/// Writers hold a connection while they wait for SQLite's write lock.
fn max_connections_for(cores: usize) -> u32 {
    cores.saturating_mul(4).clamp(10, 32) as u32
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DispatcherConfig {
    pub poll_interval_ms: u64,
    pub max_concurrent: usize,
    /// Default model tier when unspecified: "cheap"/"normal"/"powerful".
    pub default_model: String,
    /// Terminate after this long inactive with no pending callbacks or inbox.
    pub idle_timeout_secs: u64,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 500,
            max_concurrent: 5,
            default_model: "normal".into(),
            idle_timeout_secs: 60,
        }
    }
}

/// Tier name -> model value, resolved via `Config::resolve_model()`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TiersConfig {
    pub cheap: String,
    pub normal: String,
    pub powerful: String,
    /// Effort (off/low/medium/high/xhigh/max) for agents that don't pin one.
    pub default_reasoning_effort: String,
}

impl Default for TiersConfig {
    fn default() -> Self {
        Self {
            cheap: "claude-haiku-4-5".into(),
            normal: "kimi-k2.6".into(),
            powerful: "claude-opus-4-8".into(),
            default_reasoning_effort: "medium".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    /// Completed turns between Tool Scout reviews; 0 disables. Canvas settings override.
    pub scout_interval_turns: u32,
    pub search_default_limit: i64,
    pub bash: BashConfig,
    pub read_file: ReadFileConfig,
    pub web_search: WebSearchConfig,
    pub sandbox: SandboxConfig,
    /// Paths off-limits to agent file tools and bash's working_dir
    /// (`read_upload` exempt); resolved to absolute paths at startup.
    pub protected_paths: Vec<String>,
    /// Floor for `expected_wait_secs` and the callback ping repeat interval.
    pub callback_ping_interval_secs: u64,
    pub max_tool_rounds: u32,
    /// Per-turn cap on duplicate `send_message` calls to one target.
    pub max_same_target_send_messages_per_turn: u32,
    /// Per-turn cap on consecutive identical failing tool calls.
    pub failed_call_repeat_cap: u32,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            scout_interval_turns: 10,
            search_default_limit: 10,
            bash: BashConfig::default(),
            read_file: ReadFileConfig::default(),
            web_search: WebSearchConfig::default(),
            sandbox: SandboxConfig::default(),
            protected_paths: Vec::new(),
            callback_ping_interval_secs: 30,
            max_tool_rounds: 100,
            max_same_target_send_messages_per_turn: 3,
            failed_call_repeat_cap: 3,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BashConfig {
    /// Auto-yield interval; independent of the hard timeout.
    pub yield_ms: u64,
    pub max_sessions: usize,
    pub default_timeout_ms: u64,
    pub max_timeout_ms: u64,
    /// Default working directory (None = current directory).
    pub working_dir: Option<String>,
    /// Run commands as this user via `runuser` (Saturn needs privilege to drop).
    pub user: Option<String>,
    /// Pid file of the agent-namespace anchor; a live anchor is joined instead
    /// of `runuser`. `user` is still read for the home directory.
    pub namespace_pid_file: Option<String>,
    /// Overlay root chrooted into after joining; required by `namespace_pid_file`.
    pub namespace_root: Option<String>,
    /// Agent HOME inside the namespace; unset uses `user`'s passwd home.
    pub home: Option<String>,
    /// Home-relative directories prepended to the target user's inherited PATH.
    pub user_path_additions: Vec<String>,
    pub rtk: BashRtkConfig,
    /// Idle seconds before unkept background processes stop; 0 disables.
    pub idle_process_reap_secs: u64,
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            yield_ms: 20_000,
            max_sessions: 64,
            default_timeout_ms: 900_000,
            max_timeout_ms: 900_000,
            working_dir: None,
            user: None,
            namespace_pid_file: None,
            namespace_root: None,
            home: None,
            user_path_additions: Vec::new(),
            rtk: BashRtkConfig::default(),
            idle_process_reap_secs: 1800,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BashRtkConfig {
    pub enabled: bool,
    pub executable: String,
    pub helper: String,
}

impl Default for BashRtkConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            executable: "/usr/local/bin/rtk".into(),
            helper: "/usr/local/libexec/saturn-rtk-filter".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ReadFileConfig {
    pub max_lines: usize,
    pub max_binary_read_bytes: usize,
}

impl Default for ReadFileConfig {
    fn default() -> Self {
        Self {
            max_lines: 2000,
            max_binary_read_bytes: 10_485_760,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct WebSearchConfig {
    /// Fallback provider; the DB-stored selection wins when it has a key.
    pub provider: String,
    /// Fallback per-provider keys (`SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>`);
    /// DB-stored keys win.
    pub keys: HashMap<String, String>,
    pub max_results: usize,
    pub timeout_ms: u64,
    pub tavily: TavilyConfig,
    pub exa: ExaConfig,
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            provider: "tavily".into(),
            keys: HashMap::new(),
            max_results: 5,
            timeout_ms: 30_000,
            tavily: TavilyConfig::default(),
            exa: ExaConfig::default(),
        }
    }
}

impl std::fmt::Debug for WebSearchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys_redacted: HashMap<&String, &str> =
            self.keys.keys().map(|k| (k, "[REDACTED]")).collect();
        f.debug_struct("WebSearchConfig")
            .field("provider", &self.provider)
            .field("keys", &keys_redacted)
            .field("max_results", &self.max_results)
            .field("timeout_ms", &self.timeout_ms)
            .field("tavily", &self.tavily)
            .field("exa", &self.exa)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TavilyConfig {
    /// "basic" or "advanced".
    pub search_depth: String,
    pub include_answer: bool,
}

impl Default for TavilyConfig {
    fn default() -> Self {
        Self {
            search_depth: "basic".into(),
            include_answer: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ExaConfig {
    /// Passed through to Exa verbatim ("auto", "neural", "keyword", ...).
    pub search_type: String,
    pub include_text: bool,
}

impl Default for ExaConfig {
    fn default() -> Self {
        Self {
            search_type: "auto".into(),
            include_text: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    pub enabled: bool,
    /// Allowed directory roots (read+write). Defaults to CWD if empty.
    pub allowed_paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UploadsConfig {
    pub enabled: bool,
    pub dir: String,
    pub max_file_size_bytes: usize,
}

impl Default for UploadsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: "data/uploads".into(),
            max_file_size_bytes: 10_485_760,
        }
    }
}

/// Signs the `__Host-saturn_session` cookie; startup fails when unset.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    pub secret: Option<String>,
}

impl std::fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionConfig")
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Hosted tenant binding; both unset = open single-user behavior.
#[cfg(feature = "hosted")]
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct TenantConfig {
    /// `google:<sub>`: the only identity that may be auto-provisioned.
    pub owner: Option<String>,
    /// Edge<->runtime proof secret; when set, `/api/v1` requires edge transit.
    pub edge_proof: Option<String>,
}

#[cfg(feature = "hosted")]
impl std::fmt::Debug for TenantConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantConfig")
            .field("owner", &self.owner)
            .field(
                "edge_proof",
                &self.edge_proof.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

#[cfg(feature = "hosted")]
impl TenantConfig {
    /// A delimiter, whitespace or non-ASCII secret would make the header and
    /// fly-replay `state=` compares diverge, so it must fail boot instead.
    pub fn validate_edge_proof(&self) -> Result<(), String> {
        match self.edge_proof.as_deref() {
            Some(raw) => validate_edge_proof_secret(raw),
            None => Ok(()),
        }
    }
}

#[cfg(feature = "hosted")]
fn validate_edge_proof_secret(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("edge proof secret must not be empty".to_string());
    }
    if trimmed != raw {
        return Err("edge proof secret must not have leading/trailing whitespace".to_string());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(
            "edge proof secret must match ^[A-Za-z0-9_-]+$ (e.g. `openssl rand -hex 32`)"
                .to_string(),
        );
    }
    Ok(())
}

/// SHA-256 of `key` encrypts `credentials` rows; startup fails when unset.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct CredentialsConfig {
    pub key: Option<String>,
}

impl std::fmt::Debug for CredentialsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialsConfig")
            .field("key", &self.key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Operator-managed GitHub App identity; the DB registration wins over it.
#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct GithubConfig {
    pub app_id: Option<String>,
    pub app_slug: Option<String>,
    pub private_key: Option<String>,
    /// Setup/callback URL pin for host-rewriting proxies; request origin wins.
    pub callback_url: Option<String>,
    /// Post-install redirect pin; request origin wins.
    pub post_auth_redirect: Option<String>,
    pub github_base: String,
    pub api_base: String,
    /// `Config::load` copies `[paths] canvas_id` here.
    #[serde(skip)]
    pub canvas_id: String,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            app_id: None,
            app_slug: None,
            private_key: None,
            callback_url: None,
            post_auth_redirect: None,
            github_base: "https://github.com".into(),
            api_base: "https://api.github.com".into(),
            canvas_id: default_canvas_id(),
        }
    }
}

impl std::fmt::Debug for GithubConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubConfig")
            .field("app_id", &self.app_id)
            .field("app_slug", &self.app_slug)
            .field(
                "private_key",
                &self.private_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("callback_url", &self.callback_url)
            .field("post_auth_redirect", &self.post_auth_redirect)
            .finish()
    }
}

/// Command allowlist for agent-callable `create_mcp_integration`: stops an
/// agent registering a shell that re-spawns every boot. Vetted catalog
/// installs (`install_common_integration`) bypass it.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    /// Paths the agent-supplied `command` must canonicalize to; a bare name
    /// resolves on `PATH`. Empty leaves only binaries the user approves in
    /// chat, which hosted builds never offer.
    pub command_allowlist: Vec<String>,
    /// Native mode: each entry also matches its name's resolution on `PATH`.
    #[serde(skip)]
    pub native: bool,
    /// Uploads directory, which agents can write.
    #[serde(skip)]
    pub uploads_dir: Option<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            command_allowlist: vec!["/usr/bin/npx".into(), "/usr/local/bin/uvx".into()],
            native: false,
            uploads_dir: None,
        }
    }
}

/// Per-canvas data root; unset per-canvas paths derive from it at load.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    pub data_root: Option<String>,
    /// Host-level user store shared by every canvas; unset = `user.db` beside
    /// `database.path`. Never derives from `data_root`: it must sit outside
    /// every canvas root.
    pub user_store: Option<String>,
    /// Permanent canvas id (never a display name).
    pub canvas_id: String,
}

fn default_canvas_id() -> String {
    "default".to_string()
}

impl Default for PathsConfig {
    fn default() -> Self {
        Self {
            data_root: None,
            user_store: None,
            canvas_id: default_canvas_id(),
        }
    }
}

impl PathsConfig {
    /// Canvas ids are path- and SQL-inert: `[A-Za-z0-9_-]{1,64}`.
    pub fn validate_canvas_id(&self) -> Result<(), String> {
        let id = &self.canvas_id;
        let ok = !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if ok {
            Ok(())
        } else {
            Err("[paths] canvas_id must match ^[A-Za-z0-9_-]{1,64}$".to_string())
        }
    }
}

/// Set `dir` to also write a daily-rolling info-level `saturn.log` there.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct LoggingConfig {
    pub dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    /// False returns 503 on the skill REST surface and drops skill tools.
    pub enabled: bool,
    pub dir: String,
    pub max_skill_size_bytes: u64,
    /// No executables until scripts get a security pass.
    pub allowed_file_extensions: Vec<String>,
    /// Backstop before a blocking `use_skill` fork is force-terminated.
    pub sync_timeout_secs: u64,
    pub sync_poll_interval_ms: u64,
    pub scout: SkillsScoutConfig,
    /// Not a `[skills]` key: `Config::load` copies `[paths] canvas_id` here.
    #[serde(skip)]
    pub canvas_id: String,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: "data/skills".into(),
            max_skill_size_bytes: 1_048_576,
            allowed_file_extensions: ["md", "txt", "json", "yaml", "yml"].map(Into::into).into(),
            sync_timeout_secs: 3600,
            sync_poll_interval_ms: 500,
            scout: SkillsScoutConfig::default(),
            canvas_id: default_canvas_id(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SkillsScoutConfig {
    pub enabled: bool,
    pub interval_turns: u32,
    /// Anti-thrash: a scout cannot detach an attachment younger than this.
    pub detach_min_age_secs: u64,
}

impl Default for SkillsScoutConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_turns: 10,
            detach_min_age_secs: 3600,
        }
    }
}

/// Canvas-wide resource caps; `enabled = false` ignores every cap.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub enabled: bool,
    /// Live non-ephemeral agents; ephemeral forks don't count.
    pub max_persistent_agents: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_persistent_agents: 50,
        }
    }
}

/// Self-host-only surfaces, set by the launcher and off on hosted tenants.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct SelfhostConfig {
    pub managed_vm: bool,
    pub operator_token: Option<String>,
    /// Off means the Codex OAuth endpoints do not exist (the client's probe).
    pub codex_oauth: bool,
    /// Agents run as the host user with no VM or namespace boundary.
    pub native: bool,
    /// Lets native mode start with tool approval off.
    pub allow_unapproved_native: bool,
    /// 0600 `KEY=value` secrets file, read once at startup and deleted.
    pub secrets_file: Option<String>,
}

impl std::fmt::Debug for SelfhostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfhostConfig")
            .field("managed_vm", &self.managed_vm)
            .field(
                "operator_token",
                &self.operator_token.as_ref().map(|_| "<redacted>"),
            )
            .field("codex_oauth", &self.codex_oauth)
            .field("native", &self.native)
            .field("allow_unapproved_native", &self.allow_unapproved_native)
            .field("secrets_file", &self.secrets_file)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkspaceConfig {
    /// Runtime-owned jobs; configuration clones share this manager. Never persisted.
    #[serde(skip)]
    pub shells: crate::tools::shell_sessions::ShellRuntime,
    /// Per-agent workspace isolation; false shares one directory.
    pub enabled: bool,
    pub root: String,
    /// Operator paragraph appended to the system prompt; `None` keeps prompts
    /// byte-identical.
    pub mounts_note: Option<String>,
    /// Host directories auto-mode treats like the workspace for file tools.
    pub mount_dirs: Vec<String>,
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            shells: Default::default(),
            enabled: false,
            root: "/workspace".into(),
            mounts_note: None,
            mount_dirs: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    pub port: u16,
    pub host: String,
    /// Public base URL without trailing slash; required for webhooks off loopback.
    pub external_base_url: Option<String>,
    /// Public prefix (e.g. `/c/work`) for `/api/v1`, webhooks and `/health`;
    /// unprefixed `/health` always answers.
    pub path_prefix: String,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            port: 3000,
            host: "127.0.0.1".into(),
            external_base_url: None,
            path_prefix: String::new(),
        }
    }
}

impl ApiConfig {
    /// `{path_prefix}/api/v1` — the API mount and base of every API URL the
    /// runtime emits.
    pub fn api_base(&self) -> String {
        format!("{}/api/v1", self.path_prefix)
    }

    /// `""` or `/seg[/seg…]`, segments `[A-Za-z0-9._~-]`, no `.`/`..`.
    pub fn validate_path_prefix(&self) -> Result<(), String> {
        let prefix = self.path_prefix.as_str();
        if prefix.is_empty() {
            return Ok(());
        }
        let invalid = || {
            format!(
                "[api] path_prefix {prefix:?} must be empty or '/segment[/segment…]' \
                 (letters, digits, '.', '_', '~', '-'; no trailing slash)"
            )
        };
        let rest = prefix.strip_prefix('/').ok_or_else(invalid)?;
        for segment in rest.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || !segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    /// Reachable webhook base URL: http(s) only and no embedded path, so
    /// `/webhooks/<token>` always lands and no other scheme reaches agents.
    pub fn webhook_base(&self) -> Result<String, &'static str> {
        if let Some(raw) = self.external_base_url.as_deref() {
            let trimmed = raw.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(
                    "[api] external_base_url is set but empty; either remove it or supply a value like 'https://saturn.example.com'",
                );
            }
            let lower = trimmed.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Err("[api] external_base_url must start with 'http://' or 'https://'");
            }
            let after_scheme = trimmed
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or("");
            if after_scheme.contains('/') {
                return Err(
                    "[api] external_base_url must not contain a path; supply only scheme + host (+ optional port), e.g. 'https://saturn.example.com'",
                );
            }
            return Ok(trimmed.to_string());
        }
        // Only safe because no external sender can reach a loopback address.
        if matches!(self.host.as_str(), "127.0.0.1" | "::1" | "localhost") {
            return Ok(format!("http://localhost:{}", self.port));
        }
        Err(
            "[api] external_base_url must be set in saturn.toml (or SATURN_API__EXTERNAL_BASE_URL env var) for webhooks to work behind a non-loopback host",
        )
    }
}

/// Auto-compaction. Invariant of the executor's mid-turn guard:
/// `prompt < compact_threshold < max_tokens`. The gap is the turn's output
/// reservation and must also be at least one tool round of growth.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    pub max_tokens: usize,
    /// Full-prompt (history + system + tools) token count that triggers compaction.
    pub compact_threshold: usize,
    /// Recent-history budget kept after tool payload reduction; `0` summarizes all.
    pub compact_tail_tokens: usize,
}

impl Default for ContextConfig {
    fn default() -> Self {
        // Must match `saturn.toml` and `saturn.docker.toml`; a threshold past
        // ~170K re-opens the compaction loop the mid-turn guard prevents.
        Self {
            max_tokens: 200_000,
            compact_threshold: 136_000,
            compact_tail_tokens: 30_000,
        }
    }
}

/// Provider Models API endpoints; overridable for tests and air-gapped hosts.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub anthropic_models_url: String,
    pub gemini_models_url: String,
    pub openai_models_url: String,
    pub deepseek_models_url: String,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            anthropic_models_url: "https://api.anthropic.com/v1/models".into(),
            gemini_models_url: "https://generativelanguage.googleapis.com/v1beta/models".into(),
            openai_models_url: "https://api.openai.com/v1/models".into(),
            deepseek_models_url: "https://api.deepseek.com/v1/models".into(),
        }
    }
}

#[cfg(all(test, feature = "hosted"))]
mod tenant_tests {
    use super::*;

    const HEX32: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn edge_proof_accepts_only_url_safe_ascii() {
        assert!(TenantConfig::default().validate_edge_proof().is_ok());
        let cfg = TenantConfig {
            owner: None,
            edge_proof: Some(HEX32.to_string()),
        };
        assert!(cfg.validate_edge_proof().is_ok());
        assert!(validate_edge_proof_secret("abc_DEF-123").is_ok());
        for bad in ["abc;def", "  deadbeef  ", "dead beef", "caf\u{e9}1234", ""] {
            assert!(validate_edge_proof_secret(bad).is_err(), "{bad:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn logging_dir_defaults_off_and_parses_when_set() {
        assert!(LoggingConfig::default().dir.is_none());
        let cfg: LoggingConfig =
            serde_json::from_value(serde_json::json!({"dir": "/data/state/logs"})).unwrap();
        assert_eq!(cfg.dir.as_deref(), Some("/data/state/logs"));
    }

    #[test]
    fn default_pool_is_four_connections_per_core_within_10_to_32() {
        for (cores, max) in [(1, 10), (2, 10), (3, 12), (4, 16), (8, 32), (64, 32)] {
            assert_eq!(max_connections_for(cores), max, "{cores} cores");
        }
    }

    #[test]
    fn shipped_configs_leave_the_pool_size_to_the_default() {
        for shipped in [
            include_str!("../../saturn.toml"),
            include_str!("../../saturn.docker.toml"),
        ] {
            let source = config::File::from_str(shipped, config::FileFormat::Toml);
            let config = config::Config::builder().add_source(source);
            let config = config.build().unwrap();
            assert!(config.get_string("database.path").is_ok());
            assert!(config.get_int("database.max_connections").is_err());
        }
    }

    #[test]
    fn toml_and_env_max_connections_override_the_default() {
        let toml = || {
            config::Config::builder().add_source(config::File::from_str(
                "[database]\nmax_connections = 7",
                config::FileFormat::Toml,
            ))
        };
        assert_eq!(Config::load_from(toml).unwrap().database.max_connections, 7);
        // SAFETY: no other test sets or reads this variable.
        unsafe { std::env::set_var("SATURN_DATABASE__MAX_CONNECTIONS", "3") };
        let loaded = Config::load();
        unsafe { std::env::remove_var("SATURN_DATABASE__MAX_CONNECTIONS") };
        assert_eq!(loaded.unwrap().database.max_connections, 3);
    }
}

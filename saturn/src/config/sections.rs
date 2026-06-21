//! Per-subsystem configuration sections embedded in [`Config`](super::Config).
//!
//! Every sub-config struct lives here together with the `default_*`
//! functions named by its `#[serde(default = "...")]` attributes — serde
//! resolves those paths relative to the defining module, so a struct and
//! its default fns must stay co-located.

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
    /// Custom API endpoint URL. Required for non-standard providers.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Environment variable name holding the API key (e.g., "MOONSHOT_API_KEY").
    /// Mutually exclusive with `byok_provider` — validated at config-load.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// BYOK provider this alias dispatches against. When set, the resolver
    /// substitutes `provider_keys.get(p)` instead of the adapter-derived
    /// BYOK slot — required for Moonshot-via-OpenAI-adapter (and any future
    /// OpenAI-compatible provider we want first-class) so a real-OpenAI
    /// dispatch doesn't steal the Moonshot key.
    #[serde(default)]
    pub byok_provider: Option<ProviderName>,
}

/// Database connection configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DatabaseConfig {
    /// Path to SQLite database file (relative or absolute).
    #[serde(default = "default_db_path")]
    pub path: String,

    /// SQLite busy timeout in seconds.
    #[serde(default = "default_busy_timeout")]
    pub busy_timeout_secs: u64,

    /// Maximum number of connections in the pool.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,

    /// Path to the visualizer (saturn-app-server) SQLite file holding node
    /// positions. When set, canvas export/import bundles it alongside the
    /// runtime DB so layout survives a restore; when unset, positions are
    /// omitted and the canvas re-derives layout via auto-fit. The runtime
    /// treats this as an opaque file (snapshot on export, stage-on-disk on
    /// import) — it never reads the positions schema. On hosted tenants this
    /// is the sibling `/data/state/viz.db`; local dev must set it explicitly
    /// (the visualizer's default `viz-server.db` lives in a different cwd).
    #[serde(default)]
    pub viz_path: Option<String>,

    /// Upper bound (bytes) on an uploaded canvas-import archive. Sized for a
    /// full DB with history — far above the 1MB `/api/v1` ceiling, which the
    /// import route overrides for itself.
    #[serde(default = "default_import_max_bytes")]
    pub import_max_bytes: usize,
}

/// Dispatcher loop configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DispatcherConfig {
    /// How often to poll for ready agents (milliseconds).
    #[serde(default = "default_poll_interval")]
    pub poll_interval_ms: u64,

    /// Maximum number of agents to execute concurrently.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: usize,

    /// Default model tier for agents that don't specify one ("cheap", "normal", "powerful").
    #[serde(default = "default_default_model")]
    pub default_model: String,

    /// Idle timeout for auto-termination (seconds).
    /// Agents are terminated if they have no pending callbacks,
    /// no inbox messages, and haven't been active for this duration.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
}

/// Model tier configuration. Maps tier names to model aliases.
/// Values are resolved through `Config::resolve_model()` (supports built-in
/// aliases like "haiku"/"sonnet"/"opus", custom aliases from [models.*], and
/// raw genai model names).
#[derive(Debug, Clone, Deserialize)]
pub struct TiersConfig {
    #[serde(default = "default_tier_cheap")]
    pub cheap: String,
    #[serde(default = "default_tier_normal")]
    pub normal: String,
    #[serde(default = "default_tier_powerful")]
    pub powerful: String,
    /// Global default reasoning effort applied to agents that don't pin one.
    /// One of `off`/`low`/`medium`/`high`. Model-agnostic: genai no-ops it for
    /// models that can't reason.
    #[serde(default = "default_reasoning_effort")]
    pub default_reasoning_effort: String,
}

/// Tool-specific configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolsConfig {
    /// Default limit for search_agents results.
    #[serde(default = "default_search_limit")]
    pub search_default_limit: i64,

    /// Bash tool configuration.
    #[serde(default)]
    pub bash: BashConfig,

    /// read_file tool configuration.
    #[serde(default)]
    pub read_file: ReadFileConfig,

    /// web_search tool configuration.
    #[serde(default)]
    pub web_search: WebSearchConfig,

    /// Sandbox configuration for filesystem and process isolation.
    #[serde(default)]
    pub sandbox: SandboxConfig,

    /// Paths that are off-limits to agent file tools (read_file, write_file,
    /// edit_file) and to the bash tool's working_dir. Entries are resolved to
    /// absolute paths at startup. Typically used to protect Saturn's own data
    /// directory (DB + uploads) in container deployments where the in-process
    /// sandbox is disabled. read_upload is exempt — it's the designated
    /// reader for the uploads subdirectory.
    #[serde(default)]
    pub protected_paths: Vec<String>,

    /// Interval (seconds) used as both the floor for agent-provided `expected_wait_secs`
    /// and the repeat interval between subsequent callback pings.
    #[serde(default = "default_callback_ping_interval")]
    pub callback_ping_interval_secs: u64,

    /// Maximum number of tool call rounds per agent turn before forcing a stop.
    #[serde(default = "default_max_tool_rounds")]
    pub max_tool_rounds: u32,

    /// Per-turn cap on duplicate `send_message` calls to the same target.
    /// Closes the runaway-loop attractor where the LLM repeatedly fires
    /// `send_message` to one inbox across multiple rounds within a single
    /// turn.
    #[serde(default = "default_max_same_target_send_messages_per_turn")]
    pub max_same_target_send_messages_per_turn: u32,
}

/// Configuration for the bash tool.
#[derive(Debug, Clone, Deserialize)]
pub struct BashConfig {
    /// Default timeout in milliseconds.
    #[serde(default = "default_bash_timeout")]
    pub default_timeout_ms: u64,

    /// Maximum allowed timeout in milliseconds.
    #[serde(default = "default_bash_max_timeout")]
    pub max_timeout_ms: u64,

    /// Default working directory (None = current directory).
    #[serde(default)]
    pub working_dir: Option<String>,

    /// If set, commands are executed as this user via `runuser`. The Saturn
    /// process must have permission to drop privileges (typically means
    /// running as root). Used in container deployments where filesystem
    /// permissions are the enforcement mechanism for protected paths.
    #[serde(default)]
    pub user: Option<String>,
}

/// Configuration for the read_file tool.
#[derive(Debug, Clone, Deserialize)]
pub struct ReadFileConfig {
    /// Maximum number of lines to return (prevents context overflow).
    #[serde(default = "default_read_file_max_lines")]
    pub max_lines: usize,

    /// Maximum binary file size in bytes for read_file tool (default 10MB).
    #[serde(default = "default_max_binary_read_bytes")]
    pub max_binary_read_bytes: usize,
}

/// Configuration for the web_search tool.
#[derive(Clone, Deserialize)]
pub struct WebSearchConfig {
    /// Active search provider (e.g. "tavily", "exa").
    #[serde(default = "default_web_search_provider")]
    pub provider: String,

    /// Per-provider API keys. Populated from `[tools.web_search.keys]` in TOML
    /// or from `SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>` env vars. Operators
    /// can configure multiple providers simultaneously and switch by changing
    /// only the `provider` field.
    #[serde(default)]
    pub keys: HashMap<String, String>,

    /// Default maximum number of results to return.
    #[serde(default = "default_web_search_max_results")]
    pub max_results: usize,

    /// HTTP request timeout in milliseconds.
    #[serde(default = "default_web_search_timeout")]
    pub timeout_ms: u64,

    /// Tavily-specific tuning.
    #[serde(default)]
    pub tavily: TavilyConfig,

    /// Exa-specific tuning.
    #[serde(default)]
    pub exa: ExaConfig,
}

impl WebSearchConfig {
    /// API key for the currently-active provider.
    pub fn resolved_key(&self) -> Option<&str> {
        self.keys.get(&self.provider).map(String::as_str)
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

/// Tuning parameters passed to the Tavily backend.
#[derive(Debug, Clone, Deserialize)]
pub struct TavilyConfig {
    /// "basic" or "advanced".
    #[serde(default = "default_tavily_depth")]
    pub search_depth: String,
    /// If true, ask Tavily to generate an AI summary alongside results.
    #[serde(default = "default_true")]
    pub include_answer: bool,
}

impl Default for TavilyConfig {
    fn default() -> Self {
        Self {
            search_depth: default_tavily_depth(),
            include_answer: default_true(),
        }
    }
}

/// Tuning parameters passed to the Exa backend.
#[derive(Debug, Clone, Deserialize)]
pub struct ExaConfig {
    /// "auto", "neural", "keyword", "fast", etc. Check Exa's docs for the
    /// current enum — passed through as a string to avoid bounded coupling.
    #[serde(default = "default_exa_type")]
    pub search_type: String,
    /// If true, ask Exa to include snippet `text` in each result (opt-in —
    /// Exa omits text by default). Almost always what you want.
    #[serde(default = "default_true")]
    pub include_text: bool,
}

impl Default for ExaConfig {
    fn default() -> Self {
        Self {
            search_type: default_exa_type(),
            include_text: default_true(),
        }
    }
}

/// Sandbox configuration for agent tool execution.
#[derive(Debug, Clone, Deserialize)]
pub struct SandboxConfig {
    /// Whether the sandbox is enabled.
    #[serde(default = "default_sandbox_enabled")]
    pub enabled: bool,
    /// Allowed directory roots (read+write). Defaults to CWD if empty.
    #[serde(default)]
    pub allowed_paths: Vec<String>,
}

/// File upload configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct UploadsConfig {
    /// Whether file uploads are enabled.
    #[serde(default = "default_uploads_enabled")]
    pub enabled: bool,

    /// Directory to store uploaded files.
    #[serde(default = "default_uploads_dir")]
    pub dir: String,

    /// Maximum file size in bytes (default 10MB).
    #[serde(default = "default_uploads_max_file_size_bytes")]
    pub max_file_size_bytes: usize,
}

/// Session / auth configuration.
///
/// The secret is used to HMAC-sign the `saturn_session` cookie that carries
/// the authenticated user id. **It must be set explicitly** — there is no
/// default. Startup fails loudly if this is missing.
///
/// The same secret is shared with the visualizer's collaboration layer so
/// that WebSocket connections can authenticate users from the same cookie.
///
/// `Debug` is custom — secret is redacted so structured logs of the parent
/// `Config` don't dump the cookie key.
#[derive(Clone, Default, Deserialize)]
pub struct SessionConfig {
    /// Secret used to sign session cookies. Set via `SATURN_SESSION__SECRET`.
    /// Must be at least 32 bytes of high-entropy data in production.
    #[serde(default)]
    pub secret: Option<String>,
}

impl std::fmt::Debug for SessionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionConfig")
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Credential encryption configuration.
///
/// `key` derives the symmetric key used to encrypt-at-rest the values in the
/// `credentials` table (integration bearer tokens, API keys, webhook shared
/// secrets). **Must be set explicitly** — startup fails loudly if missing or
/// shorter than 32 bytes. Set via `SATURN_CREDENTIALS__KEY`.
///
/// `Debug` is custom — secret is redacted so structured logs of the parent
/// `Config` don't dump the encryption key.
#[derive(Clone, Default, Deserialize)]
pub struct CredentialsConfig {
    /// Secret used to derive the credential encryption key. Hashed via
    /// SHA-256 to produce a 32-byte ChaCha20-Poly1305 key.
    #[serde(default)]
    pub key: Option<String>,
}

impl std::fmt::Debug for CredentialsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialsConfig")
            .field("key", &self.key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// GitHub App configuration.
///
/// The canvas authenticates as a GitHub App: agents receive installation
/// access tokens minted scoped to exactly the repositories the App is
/// installed on (not an OAuth App's all-or-nothing `repo` scope). Enabled iff
/// `app_id`, `app_slug`, `private_key`, `callback_url`, and `post_auth_redirect`
/// are all set. In hosted multi-deployment setups, each deployment registers
/// its own App + setup (callback) URL.
///
/// `private_key` is redacted in `Debug` output — do not log this struct directly.
#[derive(Clone, Deserialize)]
pub struct GithubConfig {
    /// Numeric App id, used as the `iss` of the App JWT. Public; safe to ship.
    #[serde(default)]
    pub app_id: Option<String>,
    /// App slug — used to build the install URL (`/apps/<slug>/installations/new`)
    /// and the `{slug}[bot]` commit identity. Public; safe to ship.
    #[serde(default)]
    pub app_slug: Option<String>,
    /// App private key (PEM). Set via `SATURN_GITHUB__PRIVATE_KEY` env var.
    #[serde(default)]
    pub private_key: Option<String>,
    /// Fully-qualified setup (callback) URL registered on the App.
    /// e.g. "https://saturn.example.com/api/v1/auth/github/callback"
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Where to redirect the user after install. Usually the visualizer root.
    #[serde(default)]
    pub post_auth_redirect: Option<String>,
    /// Base URL for github.com (the install-URL host). Overridable for tests.
    #[serde(default = "default_github_base")]
    pub github_base: String,
    /// Base URL for REST API endpoints. Defaults to GitHub; overridable for tests.
    #[serde(default = "default_github_api_base")]
    pub api_base: String,
}

impl GithubConfig {
    /// Returns true iff the redirect URLs needed to run the browser install flow
    /// are present. This is the *URL* half of "configured"; the App identity +
    /// key (the other half) is resolved separately via
    /// `github_app::resolve_app_credentials`, since it may come from the
    /// encrypted DB registration rather than this config.
    pub fn url_configured(&self) -> bool {
        self.callback_url.is_some() && self.post_auth_redirect.is_some()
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

/// MCP integration policy. Today: command allowlist for the agent-callable
/// `create_mcp_integration` tool. Closes the persistent-RCE vector where an
/// agent registers `command="/usr/bin/bash"` and the supervisor re-spawns it
/// on every canvas boot. Catalog-driven `install_common_integration` bypasses
/// the allowlist (its entries are pre-vetted) by calling `db::create_integration`
/// directly, so out-of-the-box installs continue to work.
#[derive(Debug, Clone, Deserialize)]
pub struct McpConfig {
    /// Absolute paths that the agent-supplied `command` must canonicalize to.
    /// An empty Vec blocks every agent-direct creation (catalog still works).
    /// Default seeds the two binaries Saturn supports natively (npx for Node MCP
    /// servers, uvx for Python). Operators can extend or restrict.
    #[serde(default = "default_mcp_command_allowlist")]
    pub command_allowlist: Vec<String>,
}

fn default_mcp_command_allowlist() -> Vec<String> {
    vec!["/usr/bin/npx".to_string(), "/usr/local/bin/uvx".to_string()]
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            command_allowlist: default_mcp_command_allowlist(),
        }
    }
}

/// Skill system configuration. Key constraints:
/// - `dir` is the server-internal storage root for skill directories. Users
///   never see it; all access goes through the REST API.
/// - `max_in_system_prompt` caps how many skills' metadata get injected at
///   Level 1 disclosure. Beyond the cap, agents discover via `browse_skills`.
/// - `allowed_file_extensions` is the allowlist for supporting
///   files. Operators can widen after a security pass on script execution.
#[derive(Debug, Clone, Deserialize)]
pub struct SkillsConfig {
    /// Master switch — when false, the skill REST surface returns 503 and
    /// agent tools (added in phase 2) are absent from the schema.
    #[serde(default = "default_skills_enabled")]
    pub enabled: bool,
    /// Server-internal storage root. Default `data/skills`. Skills live under
    /// `{dir}/<name>/SKILL.md` + optional supporting files; soft-deletes go
    /// to `{dir}/_archived/`.
    #[serde(default = "default_skills_dir")]
    pub dir: String,
    /// Cap on skills surfaced in the Level 1 system-prompt injection.
    #[serde(default = "default_skills_max_in_system_prompt")]
    pub max_in_system_prompt: usize,
    /// Turns before the frozen Level-1 SKILLS section is rebuilt from the live
    /// skill set. The section is frozen between refreshes (and on compaction)
    /// so authoring a skill doesn't bust every agent's cached prompt prefix;
    /// this bounds how long a newly-authored skill stays absent from the
    /// passive list (agents can always `browse_skills` for the live set). `0`
    /// disables the freeze (rebuild every turn).
    #[serde(default = "default_skills_section_refresh_turns")]
    pub section_refresh_turns: u32,
    /// Total per-skill directory size cap. Safeguard against an
    /// agent or import accidentally creating a giant skill.
    #[serde(default = "default_skills_max_size_bytes")]
    pub max_skill_size_bytes: u64,
    /// Supporting file extension allowlist. `.md`/`.txt`/`.json`/`.yaml`/`.yml`
    /// by default — explicitly no executables until scripts get a security pass.
    #[serde(default = "default_skills_allowed_extensions")]
    pub allowed_file_extensions: Vec<String>,
    /// Backstop timeout for a synchronous `use_skill` call. A blocking caller
    /// parks until its skill fork resolves; if the fork is still pending after
    /// this many seconds it is force-terminated and the call errors. Generous
    /// by default — the primary control for a long skill is the `background`
    /// flag (and operator interrupt), not this ceiling.
    #[serde(default = "default_skills_sync_timeout_secs")]
    pub sync_timeout_secs: u64,
    /// How often a blocking `use_skill` caller polls its fork's spawn callback
    /// for completion. Bounds completion latency; the per-poll cost is one
    /// indexed primary-key read.
    #[serde(default = "default_skills_sync_poll_interval_ms")]
    pub sync_poll_interval_ms: u64,
    /// Skill-scout sub-config — the meta-agent that periodically reviews
    /// recent activity and proposes new skills. Phase 4. Stored under
    /// `[skills.scout]` in TOML.
    #[serde(default)]
    pub scout: SkillsScoutConfig,
}

/// Skill-scout configuration. Implementation lands in Phase 4; the config
/// shape is locked in Phase 1 so saturn.toml is forward-compatible.
#[derive(Debug, Clone, Deserialize)]
pub struct SkillsScoutConfig {
    /// Master switch for the meta-extraction agent. When false, no scout
    /// forks ever spawn regardless of `interval_turns`.
    #[serde(default = "default_scout_enabled")]
    pub enabled: bool,
    /// Default model (tier or alias) for the scout fork when an agent has
    /// no per-agent `skill_scout_model` override. Resolved via
    /// `Config::resolve_model` at fork time. Defaults to the cheap tier
    /// because the scout fires often and shouldn't burn the agent's budget.
    #[serde(default = "default_scout_model")]
    pub default_model: String,
    /// Fire the scout after every N completed turns per agent. Higher values
    /// = cheaper but stale; lower values = more responsive but more LLM cost.
    #[serde(default = "default_scout_interval_turns")]
    pub interval_turns: u32,
}

/// Canvas-wide resource caps. Currently only `max_persistent_agents` —
/// terminate-old-to-create-new pressure protects against runaway spawning
/// (compromised agent, broken loop, operator pasted a prompt that recurses).
/// `enabled = false` disables the gate entirely for operators
/// who want the rail off.
#[derive(Debug, Clone, Deserialize)]
pub struct LimitsConfig {
    /// Master switch for limit enforcement. When false, all caps in this
    /// struct are ignored regardless of value.
    #[serde(default = "default_limits_enabled")]
    pub enabled: bool,
    /// Maximum number of *persistent* agents (non-ephemeral, non-terminated)
    /// that can exist on the canvas at once. Ephemeral forks (`ask_agent` /
    /// schedule fires / `ask_user`) don't count — they're short-lived and
    /// would make the cap unpredictable.
    #[serde(default = "default_max_persistent_agents")]
    pub max_persistent_agents: usize,
}

/// Per-agent workspace isolation configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    /// Enable per-agent workspace isolation. When false, agents share one directory (legacy).
    #[serde(default = "default_workspace_enabled")]
    pub enabled: bool,
    /// Root directory for all workspaces.
    #[serde(default = "default_workspace_root")]
    pub root: String,
}

/// HTTP API server configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiConfig {
    /// Port to bind the HTTP server to.
    #[serde(default = "default_api_port")]
    pub port: u16,

    /// Host address to bind the HTTP server to.
    #[serde(default = "default_api_host")]
    pub host: String,

    /// Public-facing base URL (no trailing slash), e.g. `https://saturn.example.com`.
    /// Required for `create_inbound_webhook` to mint a paste-ready URL when
    /// Saturn is not bound to loopback. When unset and `host` is loopback, the
    /// webhook tool falls back to `http://localhost:<port>` for dev ergonomics.
    /// Set via `SATURN_API__EXTERNAL_BASE_URL` or `[api] external_base_url` in saturn.toml.
    #[serde(default)]
    pub external_base_url: Option<String>,
}

impl ApiConfig {
    /// Resolve the base URL the webhook receiver is publicly reachable at.
    /// Returns `Err(&'static str)` with operator-readable guidance when no
    /// usable URL can be derived. Validates scheme (`http`/`https` only) and
    /// rejects embedded paths so `/webhooks/<token>` always lands at the
    /// receiver — without these guards an operator typo like
    /// `external_base_url = "javascript:..."` or `https://saturn.example.com/v1`
    /// would mint URLs that 404 (or worse, smuggle non-http schemes into the
    /// agent's tool response, where they get pasted into external systems).
    pub fn webhook_base(&self) -> Result<String, &'static str> {
        if let Some(raw) = self.external_base_url.as_deref() {
            let trimmed = raw.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(
                    "[api] external_base_url is set but empty; either remove it or supply a value like 'https://saturn.example.com'",
                );
            }
            // Scheme whitelist. Reject `javascript:`, `data:`, scheme-less
            // values, etc. Comparison is case-insensitive (RFC 3986).
            let lower = trimmed.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Err("[api] external_base_url must start with 'http://' or 'https://'");
            }
            // Embedded-path check: split off scheme, find the first '/' in the
            // authority+ portion. Trailing slash was already stripped above,
            // so any remaining slash means the operator put a path on it.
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
        // Loopback dev fallback: only safe because no external sender can
        // reach a loopback address anyway.
        if matches!(self.host.as_str(), "127.0.0.1" | "::1" | "localhost") {
            return Ok(format!("http://localhost:{}", self.port));
        }
        Err(
            "[api] external_base_url must be set in saturn.toml (or SATURN_API__EXTERNAL_BASE_URL env var) for webhooks to work behind a non-loopback host",
        )
    }
}

/// Context management configuration for auto-compaction.
///
/// **Sizing invariant** (tracked by the executor's mid-turn guard):
/// `(history + system_prompt + tools_def) < compact_threshold < max_tokens`.
/// One round of tool calls can grow the prompt by roughly
/// `(N_tools_per_round × MAX_TOOL_RESPONSE_CHARS) / 4`. Pick
/// `max_tokens - compact_threshold` ≥ that worst case so a single tool round
/// can't blow the model max even when the threshold check trips.
#[derive(Debug, Clone, Deserialize)]
pub struct ContextConfig {
    /// Model's maximum context window in tokens.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: usize,

    /// Trigger compaction when the *full* prompt (history + system_prompt +
    /// tools_def) exceeds this token count. Must leave headroom for one
    /// tool round of growth — see the struct doc-comment's invariant.
    #[serde(default = "default_compact_threshold")]
    pub compact_threshold: usize,

    /// When compaction runs, keep this many tokens of the most recent history
    /// verbatim and summarize only what came before. Preserves the agent's
    /// active train of thought across compaction. Set to 0 to disable
    /// tail-preservation entirely — compaction then falls back to summarizing
    /// the whole history into one row (the pre-tail-preservation behavior).
    ///
    /// Rule of thumb: leave ≥ 80K of headroom under `compact_threshold` so
    /// `summary + tail + system_prompt + tools_def` still fits the model on
    /// the next turn. At default (`compact_threshold=160K`, `max_tokens=200K`),
    /// 30K tail leaves ~130K for the summarized prefix + overhead.
    #[serde(default = "default_compact_tail_tokens")]
    pub compact_tail_tokens: usize,
}

// =============================================================================
// Default value functions
// =============================================================================

fn default_db_path() -> String {
    "data/saturn.db".into()
}

fn default_busy_timeout() -> u64 {
    30
}

fn default_max_connections() -> u32 {
    10
}

fn default_import_max_bytes() -> usize {
    512 * 1024 * 1024 // 512MB
}

fn default_poll_interval() -> u64 {
    500
}

fn default_max_concurrent() -> usize {
    5
}

fn default_default_model() -> String {
    "normal".into()
}

fn default_tier_cheap() -> String {
    "haiku".into()
}

fn default_tier_normal() -> String {
    "kimi".into()
}

fn default_tier_powerful() -> String {
    "opus".into()
}

fn default_reasoning_effort() -> String {
    "medium".into()
}

fn default_idle_timeout() -> u64 {
    60
}

fn default_search_limit() -> i64 {
    10
}

fn default_bash_timeout() -> u64 {
    30_000 // 30 seconds
}

fn default_bash_max_timeout() -> u64 {
    120_000 // 2 minutes
}

fn default_read_file_max_lines() -> usize {
    2000
}

fn default_max_binary_read_bytes() -> usize {
    10_485_760 // 10MB
}

fn default_web_search_provider() -> String {
    "tavily".into()
}

fn default_web_search_max_results() -> usize {
    5
}

fn default_web_search_timeout() -> u64 {
    30_000
}

fn default_tavily_depth() -> String {
    "basic".into()
}

fn default_exa_type() -> String {
    "auto".into()
}

fn default_true() -> bool {
    true
}

fn default_callback_ping_interval() -> u64 {
    30
}

fn default_max_tool_rounds() -> u32 {
    100 // generous default; most turns use <10 rounds
}

fn default_max_same_target_send_messages_per_turn() -> u32 {
    3
}

fn default_github_base() -> String {
    "https://github.com".into()
}

fn default_github_api_base() -> String {
    "https://api.github.com".into()
}

fn default_limits_enabled() -> bool {
    true
}

fn default_skills_enabled() -> bool {
    true
}

fn default_skills_dir() -> String {
    "data/skills".into()
}

fn default_skills_max_in_system_prompt() -> usize {
    30
}

fn default_skills_section_refresh_turns() -> u32 {
    50
}

fn default_skills_max_size_bytes() -> u64 {
    // 1 MiB per skill directory. Safeguard against accidental
    // giant skills (e.g. a paste of a long file into the body). Operator
    // can raise once usage patterns are known.
    1_048_576
}

fn default_skills_allowed_extensions() -> Vec<String> {
    vec![
        "md".into(),
        "txt".into(),
        "json".into(),
        "yaml".into(),
        "yml".into(),
    ]
}

fn default_skills_sync_timeout_secs() -> u64 {
    // 15 minutes — a backstop for a wedged fork, not a tight policy. Well past
    // bash's 600s ceiling; genuinely long skills should use `background:true`.
    900
}

fn default_skills_sync_poll_interval_ms() -> u64 {
    500
}

fn default_scout_enabled() -> bool {
    true
}

fn default_scout_model() -> String {
    "cheap".into()
}

fn default_scout_interval_turns() -> u32 {
    10
}

fn default_max_persistent_agents() -> usize {
    50
}

fn default_workspace_enabled() -> bool {
    false
}

fn default_workspace_root() -> String {
    "/workspace".into()
}

fn default_sandbox_enabled() -> bool {
    false
}

fn default_uploads_enabled() -> bool {
    true
}

fn default_uploads_dir() -> String {
    "data/uploads".into()
}

fn default_uploads_max_file_size_bytes() -> usize {
    10_485_760 // 10MB
}

fn default_api_port() -> u16 {
    3000
}

fn default_api_host() -> String {
    "127.0.0.1".into()
}

fn default_max_tokens() -> usize {
    200_000
}

fn default_compact_threshold() -> usize {
    // 160K leaves a 40K-token margin under the 200K default max — enough for
    // ~5 tool calls × 30K-char responses (≈7.5K tokens each) plus a few K of
    // assistant text. Match `saturn.docker.toml`. Bumping this past ~170K
    // re-opens the death-loop the mid-turn guard is supposed to prevent.
    160_000
}

fn default_compact_tail_tokens() -> usize {
    // 30K keeps the last few turns intact (≈10–20 messages depending on
    // tool-result size) so the agent's active train of thought survives
    // compaction. Pre-tail budget is ~130K under the 160K trigger — enough
    // for a meaningful summary without flirting with the model max.
    30_000
}

// =============================================================================
// Default implementations
// =============================================================================

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            path: default_db_path(),
            busy_timeout_secs: default_busy_timeout(),
            max_connections: default_max_connections(),
            viz_path: None,
            import_max_bytes: default_import_max_bytes(),
        }
    }
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: default_poll_interval(),
            max_concurrent: default_max_concurrent(),
            default_model: default_default_model(),
            idle_timeout_secs: default_idle_timeout(),
        }
    }
}

impl Default for TiersConfig {
    fn default() -> Self {
        Self {
            cheap: default_tier_cheap(),
            normal: default_tier_normal(),
            powerful: default_tier_powerful(),
            default_reasoning_effort: default_reasoning_effort(),
        }
    }
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            search_default_limit: default_search_limit(),
            bash: BashConfig::default(),
            read_file: ReadFileConfig::default(),
            web_search: WebSearchConfig::default(),
            sandbox: SandboxConfig::default(),
            protected_paths: Vec::new(),
            callback_ping_interval_secs: default_callback_ping_interval(),
            max_tool_rounds: default_max_tool_rounds(),
            max_same_target_send_messages_per_turn: default_max_same_target_send_messages_per_turn(
            ),
        }
    }
}

impl Default for ReadFileConfig {
    fn default() -> Self {
        Self {
            max_lines: default_read_file_max_lines(),
            max_binary_read_bytes: default_max_binary_read_bytes(),
        }
    }
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            provider: default_web_search_provider(),
            keys: HashMap::new(),
            max_results: default_web_search_max_results(),
            timeout_ms: default_web_search_timeout(),
            tavily: TavilyConfig::default(),
            exa: ExaConfig::default(),
        }
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: default_sandbox_enabled(),
            allowed_paths: Vec::new(),
        }
    }
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: default_bash_timeout(),
            max_timeout_ms: default_bash_max_timeout(),
            working_dir: None,
            user: None,
        }
    }
}

impl Default for UploadsConfig {
    fn default() -> Self {
        Self {
            enabled: default_uploads_enabled(),
            dir: default_uploads_dir(),
            max_file_size_bytes: default_uploads_max_file_size_bytes(),
        }
    }
}

impl Default for WorkspaceConfig {
    fn default() -> Self {
        Self {
            enabled: default_workspace_enabled(),
            root: default_workspace_root(),
        }
    }
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            enabled: default_limits_enabled(),
            max_persistent_agents: default_max_persistent_agents(),
        }
    }
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: default_skills_enabled(),
            dir: default_skills_dir(),
            max_in_system_prompt: default_skills_max_in_system_prompt(),
            section_refresh_turns: default_skills_section_refresh_turns(),
            max_skill_size_bytes: default_skills_max_size_bytes(),
            allowed_file_extensions: default_skills_allowed_extensions(),
            sync_timeout_secs: default_skills_sync_timeout_secs(),
            sync_poll_interval_ms: default_skills_sync_poll_interval_ms(),
            scout: SkillsScoutConfig::default(),
        }
    }
}

impl Default for SkillsScoutConfig {
    fn default() -> Self {
        Self {
            enabled: default_scout_enabled(),
            default_model: default_scout_model(),
            interval_turns: default_scout_interval_turns(),
        }
    }
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            app_id: None,
            app_slug: None,
            private_key: None,
            callback_url: None,
            post_auth_redirect: None,
            github_base: default_github_base(),
            api_base: default_github_api_base(),
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            port: default_api_port(),
            host: default_api_host(),
            external_base_url: None,
        }
    }
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            max_tokens: default_max_tokens(),
            compact_threshold: default_compact_threshold(),
            compact_tail_tokens: default_compact_tail_tokens(),
        }
    }
}

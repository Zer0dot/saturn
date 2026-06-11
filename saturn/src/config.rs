//! Application configuration with layered loading.
//!
//! Config is loaded from (in priority order):
//! 1. Defaults (code)
//! 2. Config file (saturn.toml)
//! 3. Environment variables (SATURN_*)
//! 4. CLI arguments (applied in main.rs)

use crate::provider_keys::{ProviderKeys, ProviderName};
use genai::adapter::AdapterKind;
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ServiceTarget};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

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

/// Resolved tier mappings. Carries both the resolved genai model strings
/// (used at dispatch time) and the user-facing aliases (returned by
/// `GET /api/v1/settings/tier-models` and the default-tier selector).
/// Constructed at startup from DB-backed overrides + `saturn.toml` defaults
/// and held in `Arc<RwLock<…>>` so live updates from the settings API are
/// visible to the dispatcher/executor on the very next turn.
#[derive(Debug, Clone)]
pub struct ResolvedTiers {
    /// Fully resolved genai model string for each tier — what the LLM
    /// dispatch uses. e.g. `"claude-haiku-4-5"`, `"openai::kimi-k2.6"`.
    pub cheap: String,
    pub normal: String,
    pub powerful: String,
    /// Resolved model for the currently-selected default tier. Mirrors
    /// one of `cheap`/`normal`/`powerful` depending on `default_tier`.
    pub default_model: String,
    /// User-facing alias strings as POSTed / configured. Returned by GET
    /// for round-trip POSTability.
    pub cheap_alias: String,
    pub normal_alias: String,
    pub powerful_alias: String,
    /// Which tier slot drives `default_model` — one of `cheap`/`normal`/`powerful`.
    pub default_tier: String,
    /// Global default reasoning effort (`off`/`low`/`medium`/`high`). Read at
    /// dispatch as the fallback when an agent has no per-agent override.
    pub reasoning_effort: String,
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

/// GitHub OAuth App configuration.
///
/// Enabled iff both `client_id` and `client_secret` are set. The callback URL
/// is configured once per deployment and must match what's registered on the
/// OAuth App at github.com. In hosted multi-deployment setups, each
/// deployment gets its own OAuth App + callback URL.
///
/// Secret is redacted in `Debug` output — do not log this struct directly.
#[derive(Clone, Deserialize)]
pub struct GithubConfig {
    /// OAuth App client ID. Public identifier; safe to ship in config.
    #[serde(default)]
    pub client_id: Option<String>,
    /// OAuth App client secret. Set via `SATURN_GITHUB__CLIENT_SECRET` env var.
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Fully-qualified callback URL registered on the OAuth App.
    /// e.g. "https://saturn.example.com/api/v1/auth/github/callback"
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Where to redirect the user after successful auth. Usually the visualizer root.
    #[serde(default)]
    pub post_auth_redirect: Option<String>,
    /// OAuth scopes to request. Space-separated (GitHub convention).
    #[serde(default = "default_github_scope")]
    pub scope: String,
    /// Base URL for OAuth endpoints. Defaults to GitHub; overridable for tests.
    #[serde(default = "default_github_oauth_base")]
    pub oauth_base: String,
    /// Base URL for REST API endpoints. Defaults to GitHub; overridable for tests.
    #[serde(default = "default_github_api_base")]
    pub api_base: String,
}

impl GithubConfig {
    /// Returns true iff enough config is present to initiate OAuth.
    pub fn is_configured(&self) -> bool {
        self.client_id.is_some()
            && self.client_secret.is_some()
            && self.callback_url.is_some()
            && self.post_auth_redirect.is_some()
    }
}

impl std::fmt::Debug for GithubConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubConfig")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("callback_url", &self.callback_url)
            .field("post_auth_redirect", &self.post_auth_redirect)
            .field("scope", &self.scope)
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

/// Skill system configuration. See `(private notes)` for
/// the design rationale; key constraints:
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

fn default_github_scope() -> String {
    "repo read:user user:email workflow".into()
}

fn default_github_oauth_base() -> String {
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
            client_id: None,
            client_secret: None,
            callback_url: None,
            post_auth_redirect: None,
            scope: default_github_scope(),
            oauth_base: default_github_oauth_base(),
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
        }
        out.extend(self.tools.protected_paths.iter().cloned());
        out
    }

    /// Merged view of compiled-in built-in aliases (e.g. `kimi`) overlaid
    /// with operator `[models.*]` entries. Operator entries with the same
    /// key win — a `[models.kimi]` stanza in `saturn.toml` overrides the
    /// built-in (custom Moonshot deployment, pinned model version, etc.).
    pub fn merged_models(&self) -> HashMap<String, ModelConfig> {
        let mut models = builtin_models();
        for (k, v) in &self.models {
            models.insert(k.clone(), v.clone());
        }
        models
    }

    /// Resolve a CLI model alias to a genai model string.
    ///
    /// Built-in CLI shortcuts (haiku/sonnet/opus) resolve via the bare-name
    /// arm of the `BUILTIN_MODELS` table; the built-in `kimi` alias (and
    /// operator `[models.*]` entries) resolve to namespaced
    /// `adapter::model_name` strings via the merged models map. Anything
    /// unknown passes through verbatim (genai native names like "openai::gpt-4o").
    pub fn resolve_model(&self, alias: &str) -> String {
        // BUILTIN_MODELS table is the source-of-truth for built-in alias
        // shapes. Bare-genai-name entries (no `::` in genai_name) resolve
        // here directly — genai routes them by model name. Namespaced
        // entries fall through to the merged_models() lookup below, which
        // materializes them as ModelConfig rows (so the resolver picks up
        // endpoint + byok_provider overrides).
        if let Some(entry) = BUILTIN_MODELS
            .iter()
            .find(|m| m.id == alias && !m.genai_name.contains("::"))
        {
            return entry.genai_name.to_string();
        }

        // Merged built-in + operator [models.*] aliases.
        if let Some(model_config) = self.merged_models().get(alias) {
            return format!("{}::{}", model_config.adapter, model_config.model_name);
        }

        // Pass through verbatim (genai native model names)
        alias.to_string()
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

    /// Resolve the tier configuration into fully resolved model strings.
    /// Used by both startup (via saturn.toml `[tiers]`) and the runtime
    /// settings handler (via DB overrides — see `build_resolved_tiers`).
    pub fn resolve_tiers(&self) -> Result<ResolvedTiers, String> {
        build_resolved_tiers(
            self,
            &self.tiers.cheap,
            &self.tiers.normal,
            &self.tiers.powerful,
            &self.dispatcher.default_model,
            &self.tiers.default_reasoning_effort,
        )
    }

    /// True if `value` is a known alias (CLI shortcut, built-in, operator
    /// `[models.*]` entry) or a raw namespaced genai model name. Used by
    /// every API surface that accepts a model string (tier-models endpoint,
    /// `POST /agents`, `PUT /agents/{id}`) to catch typos before they reach
    /// dispatch and surface as a runtime adapter mis-route.
    pub fn is_valid_model_value(&self, value: &str) -> bool {
        if matches!(value, "haiku" | "sonnet" | "opus") {
            return true;
        }
        if self.merged_models().contains_key(value) {
            return true;
        }
        // Namespaced genai model names (e.g. "openai::gpt-4o") pass through
        // resolve_model verbatim and are valid by construction.
        value.contains("::")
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

impl ResolvedTiers {
    /// Resolve a tier name to its model string. None = default.
    pub fn resolve(&self, tier: Option<&str>) -> Result<String, String> {
        match tier {
            None => Ok(self.default_model.clone()),
            Some("cheap") => Ok(self.cheap.clone()),
            Some("normal") => Ok(self.normal.clone()),
            Some("powerful") => Ok(self.powerful.clone()),
            Some(other) => Err(format!(
                "Invalid model tier '{}'. Must be one of: cheap, normal, powerful",
                other,
            )),
        }
    }
}

/// Build a `ResolvedTiers` from per-tier aliases + a default-tier selector.
/// Shared by `Config::resolve_tiers` (startup, saturn.toml-only path) and
/// `db::load_tier_settings` (startup + runtime, DB-overlay path).
pub fn build_resolved_tiers(
    config: &Config,
    cheap_alias: &str,
    normal_alias: &str,
    powerful_alias: &str,
    default_tier: &str,
    reasoning_effort: &str,
) -> Result<ResolvedTiers, String> {
    let cheap = config.resolve_model(cheap_alias);
    let normal = config.resolve_model(normal_alias);
    let powerful = config.resolve_model(powerful_alias);

    let default_model = match default_tier {
        "cheap" => cheap.clone(),
        "normal" => normal.clone(),
        "powerful" => powerful.clone(),
        other => {
            return Err(format!(
                "Invalid default_tier '{}'. Must be one of: cheap, normal, powerful",
                other,
            ))
        }
    };

    Ok(ResolvedTiers {
        cheap,
        normal,
        powerful,
        default_model,
        cheap_alias: cheap_alias.to_string(),
        normal_alias: normal_alias.to_string(),
        powerful_alias: powerful_alias.to_string(),
        default_tier: default_tier.to_string(),
        reasoning_effort: reasoning_effort.to_string(),
    })
}

/// Parse a stored/configured reasoning-effort string into a genai effort.
/// `""`/`"off"`/`"none"` -> `None` (thinking left unset); other keywords
/// (`"low"`/`"medium"`/`"high"`/…) reuse genai's own `FromStr`.
pub fn parse_reasoning_effort(value: &str) -> Option<genai::chat::ReasoningEffort> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "none" => None,
        other => other.parse::<genai::chat::ReasoningEffort>().ok(),
    }
}

/// True if `value` is an accepted reasoning-effort setting. Used by the API
/// surfaces that accept an effort string (global default + per-agent override),
/// mirroring `Config::is_valid_model_value`.
pub fn is_valid_reasoning_effort(value: &str) -> bool {
    matches!(value, "off" | "low" | "medium" | "high")
}

/// One row of the per-dispatch overrides map. `byok_provider` (if set)
/// takes precedence over `api_key_env`; mutual exclusion is enforced at
/// config-load via `validate_model_config`. `resolved_key` is set only for
/// DB-backed custom-provider models (decrypted in-memory; never serialized,
/// redacted in `Debug`) and short-circuits auth to the carried key.
#[derive(Clone, Default)]
pub struct ModelOverride {
    pub endpoint: Option<String>,
    pub api_key_env: Option<String>,
    pub byok_provider: Option<ProviderName>,
    /// Decrypted API key for a DB-backed custom-provider model. In-memory
    /// only — loaded from the encrypted `credentials` row at startup / on
    /// registry mutation. Takes precedence over every other auth branch.
    pub resolved_key: Option<String>,
}

impl std::fmt::Debug for ModelOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelOverride")
            .field("endpoint", &self.endpoint)
            .field("api_key_env", &self.api_key_env)
            .field("byok_provider", &self.byok_provider)
            .field("resolved_key", &self.resolved_key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

/// Map of full namespaced genai model string → override entry. Holds the
/// merged `[models.X]` config entries (built-in aliases + operator overrides)
/// plus DB-backed custom-provider models folded in at startup / on mutation.
/// Wrapped in `Arc<RwLock<…>>` at the app layer: read by the genai resolver
/// closure and the executor pre-LLM gate on every dispatch, rewritten (in
/// place) when the custom-provider registry changes — no restart.
pub type ModelOverridesMap = HashMap<String, ModelOverride>;

/// One row in the built-in model registry. Source-of-truth for every
/// CLI-shortcut alias (`haiku`/`sonnet`/`opus`/`kimi`); drives the
/// `GET /api/v1/models` discovery endpoint, `Config::resolve_model`'s
/// alias lookup, and `builtin_models()`'s `ModelConfig` construction.
///
/// `genai_name` is bare (`"claude-haiku-4-5"`) when genai auto-routes by
/// model name to a built-in adapter, or namespaced (`"openai::kimi-k2.6"`)
/// when alias-level routing is required (custom endpoint, alias-specific
/// BYOK provider). Namespaced entries also need an `endpoint` value;
/// `builtin_models()` materializes them into `ModelConfig` rows so the
/// resolver picks up the override.
///
/// **Bump site:** adding a new built-in alias requires a new row here.
/// `builtin_label`'s job is handled by the `label` field; no second
/// static map to keep in sync.
pub struct BuiltinModel {
    pub id: &'static str,
    pub genai_name: &'static str,
    pub provider: ProviderName,
    pub label: &'static str,
    /// Custom endpoint URL — set for OpenAI-compatible providers like
    /// Moonshot. `None` for native genai adapters that hit their default
    /// endpoint.
    pub endpoint: Option<&'static str>,
    /// Picker grouping hint (`cheap`|`normal`|`powerful`); surfaced by
    /// `GET /models` as `tier_hint`. Display-only — not the `[tiers]` system.
    pub tier_hint: Option<&'static str>,
    /// Featured in the picker's "Recommended" section.
    pub recommended: bool,
}

/// Compiled-in registry of built-in model aliases. Order is API-stable
/// (the `GET /models` endpoint returns entries in this order). Kimi is the
/// only entry that requires alias-level BYOK routing today; haiku/sonnet/opus
/// dispatch via `AdapterKind::Anthropic` and need no endpoint override.
pub const BUILTIN_MODELS: &[BuiltinModel] = &[
    BuiltinModel {
        id: "haiku",
        genai_name: "claude-haiku-4-5",
        provider: ProviderName::Anthropic,
        label: "Claude Haiku 4.5",
        endpoint: None,
        tier_hint: Some("cheap"),
        recommended: false,
    },
    BuiltinModel {
        id: "sonnet",
        genai_name: "claude-sonnet-4-6",
        provider: ProviderName::Anthropic,
        label: "Claude Sonnet 4.6",
        endpoint: None,
        tier_hint: Some("normal"),
        recommended: false,
    },
    BuiltinModel {
        id: "opus",
        genai_name: "claude-opus-4-7",
        provider: ProviderName::Anthropic,
        label: "Claude Opus 4.7",
        endpoint: None,
        tier_hint: Some("powerful"),
        recommended: true,
    },
    // Endpoint matches the international (`.ai`) Moonshot deployment used
    // in saturn.docker.toml — not the China-region (`.cn`) endpoint which
    // requires a Chinese phone number. Alias name `kimi` matches the model
    // family; BYOK slot is `moonshot` to match the `MOONSHOT_API_KEY`
    // convention and the company-name pattern of every other provider.
    BuiltinModel {
        id: "kimi",
        genai_name: "openai::kimi-k2.6",
        provider: ProviderName::Moonshot,
        label: "Kimi K2.6 (Moonshot)",
        endpoint: Some("https://api.moonshot.ai/v1/"),
        tier_hint: Some("normal"),
        recommended: false,
    },
];

/// Built-in model aliases compiled into the binary, in `ModelConfig` shape
/// suitable for `merged_models()` overlay. Only entries with namespaced
/// `genai_name` (those needing alias-level routing — endpoint override or
/// BYOK-provider override) materialize here; bare-genai-name aliases like
/// haiku/sonnet/opus resolve through `resolve_model`'s direct table lookup.
///
/// Operator `[models.X]` entries with the same key win over these via
/// `merged_models()`'s overlay.
fn builtin_models() -> HashMap<String, ModelConfig> {
    let mut m = HashMap::new();
    for entry in BUILTIN_MODELS {
        // Bare genai names (haiku/sonnet/opus) need no ModelConfig — the
        // resolver returns them as-is and genai routes by model name.
        let Some((adapter, model_name)) = entry.genai_name.split_once("::") else {
            continue;
        };
        m.insert(
            entry.id.to_string(),
            ModelConfig {
                adapter: adapter.to_string(),
                model_name: model_name.to_string(),
                endpoint: entry.endpoint.map(str::to_string),
                api_key_env: None,
                byok_provider: Some(entry.provider),
            },
        );
    }
    m
}

/// Validate a single `ModelConfig`'s field constraints. Currently: reject
/// entries that set both `api_key_env` and `byok_provider` (only one auth
/// source per alias).
pub fn validate_model_config(alias: &str, mc: &ModelConfig) -> Result<(), String> {
    if mc.api_key_env.is_some() && mc.byok_provider.is_some() {
        return Err(format!(
            "[models.{}]: api_key_env and byok_provider are mutually exclusive; \
             set only one — api_key_env reads from the process env, byok_provider \
             reads from the BYOK store",
            alias
        ));
    }
    Ok(())
}

/// Build the per-dispatch overrides map from the merged models map (built-in
/// aliases + operator `[models.*]` entries). Keyed by the full namespaced
/// genai model string (e.g. `"openai::kimi-k2.6"`). Shared at runtime by:
///   - `build_service_target_resolver` (resolver path — applies overrides
///     during genai dispatch).
///   - `check_provider_key_required` in the executor (pre-LLM gate —
///     skips halting when a custom `api_key_env` is configured, and checks
///     the alias-specified `byok_provider` slot before falling back to the
///     adapter-derived BYOK slot).
/// Normalize a provider base URL for genai's `Url::join`, which appends
/// `chat/completions` (etc.) *relative* to the base — so the base MUST end in a
/// trailing slash or `Url::join` drops the last path segment. Idempotent.
pub fn normalize_base_url(url: &str) -> String {
    if url.ends_with('/') {
        url.to_string()
    } else {
        format!("{url}/")
    }
}

pub fn build_models_overrides(models: &HashMap<String, ModelConfig>) -> ModelOverridesMap {
    models
        .values()
        .map(|mc| {
            let genai_name = format!("{}::{}", mc.adapter, mc.model_name);
            (
                genai_name,
                ModelOverride {
                    endpoint: mc.endpoint.clone(),
                    api_key_env: mc.api_key_env.clone(),
                    byok_provider: mc.byok_provider,
                    resolved_key: None,
                },
            )
        })
        .collect()
}

/// Resolve which BYOK provider slot (if any) backs a given dispatch. Pure
/// function over the captured overrides — does NOT read `ProviderKeys`. Used
/// by both `resolve_byok_auth` (auth path) and `check_provider_key_required`
/// (pre-LLM gate) so they agree on which slot a given model dispatches
/// against.
///
/// Resolution order:
/// 1. Alias-level `byok_provider` (e.g. built-in `kimi` alias → Moonshot slot).
/// 2. Adapter-derived BYOK mapping (`AdapterKind::Anthropic` → Anthropic slot).
///
/// Returns `None` when the dispatch does NOT route through a BYOK slot:
/// custom-env-routed (`api_key_env` set), unmapped adapter (Ollama,
/// Together, Vertex, etc.), or any combination thereof.
pub fn resolve_required_byok_provider(
    overrides: &ModelOverridesMap,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<ProviderName> {
    if let Some(ovr) = overrides.get(model_name) {
        if ovr.api_key_env.is_some() {
            return None;
        }
        if let Some(p) = ovr.byok_provider {
            return Some(p);
        }
    }
    ProviderName::from_adapter_kind(adapter_kind)
}

/// Auth resolution for a single dispatch — extracted from the resolver
/// closure so it can be unit-tested without constructing a `ServiceTarget`.
/// Pure function over the captured state.
///
/// Returns `Some(auth)` when the resolver should OVERRIDE genai's
/// `default_auth(adapter)`. Returns `None` when the resolver should leave
/// `service_target.auth` alone so genai's per-adapter default takes effect
/// (env reads for adapters Saturn doesn't BYOK-route — Vertex / Together /
/// Fireworks / Bigmodel / Aliyun / Nebius / Mimo / Zai).
///
/// Resolution order:
/// 0. **Custom-provider key** — a DB-backed custom model carries its own
///    decrypted key (`resolved_key`); returns `Some(AuthData::Key(key))`.
/// 1. **Custom-model env name** wins if `[models.X.api_key_env]` is set —
///    returns `Some(AuthData::FromEnv(env_name))` regardless of adapter.
/// 2. **Alias-level `byok_provider`** — e.g. built-in `kimi` alias routes
///    to the Kimi BYOK slot even though its adapter is OpenAI.
/// 3. **Adapter-derived BYOK** — if the adapter maps to a `ProviderName`,
///    look up the captured value. Returns `Some(AuthData::Key(captured))`
///    or `Some(AuthData::None)` if the slot is empty (BYOK-only intent:
///    a built-in adapter without a captured key must NOT fall back to
///    env; the pre-LLM gate halts the agent with an actionable message).
/// 4. **Unmapped adapter, no override** — returns `None` so genai's
///    `default_auth()` env read keeps working for operators who use
///    non-BYOK adapters via env vars.
///
/// Critical contracts:
/// - A `[models.X]` entry with both `endpoint=None` AND `api_key_env=None`
///   AND `byok_provider=None` MUST fall through to BYOK on a mapped adapter.
/// - An UNMAPPED adapter without a custom override MUST NOT have its auth
///   clobbered.
pub fn resolve_byok_auth(
    overrides: &ModelOverridesMap,
    provider_keys: &Arc<RwLock<ProviderKeys>>,
    model_name: &str,
    adapter_kind: AdapterKind,
) -> Option<AuthData> {
    if let Some(ovr) = overrides.get(model_name) {
        // DB-backed custom-provider model: use its own decrypted key.
        if let Some(key) = &ovr.resolved_key {
            return Some(AuthData::from_single(key.clone()));
        }
        if let Some(env_name) = &ovr.api_key_env {
            return Some(AuthData::from_env(env_name.clone()));
        }
    }
    let provider = resolve_required_byok_provider(overrides, model_name, adapter_kind)?;
    let key = {
        let guard = provider_keys.read().expect("provider_keys RwLock poisoned");
        guard.get(provider).map(str::to_string)
    };
    Some(match key {
        Some(k) => AuthData::from_single(k),
        None => AuthData::None,
    })
}

/// Build a `ServiceTargetResolver` that swaps in auth (and optional endpoint
/// overrides for custom models) at every genai dispatch. Resolver closure
/// is thin — auth resolution delegates to `resolve_byok_auth`.
pub fn build_service_target_resolver(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> ServiceTargetResolver {
    ServiceTargetResolver::from_resolver_fn(move |mut service_target: ServiceTarget| {
        let model_name = service_target.model.model_name.to_string();

        // Read the live override map once for both endpoint + auth. The
        // closure is synchronous (no `.await`), so holding the read guard
        // across its body is fine; the map is rewritten only on a
        // custom-provider registry mutation.
        let overrides_guard = overrides.read().unwrap_or_else(|e| e.into_inner());

        // Apply custom-endpoint override independently of auth — operator
        // may point a built-in adapter at a compatible alternate endpoint
        // and still want BYOK to supply the key for it.
        if let Some(ovr) = overrides_guard.get(&model_name) {
            if let Some(url) = &ovr.endpoint {
                service_target.endpoint = Endpoint::from_owned(url.clone());
            }
        }

        // Only override auth when the helper returns Some — leaving the
        // service_target's existing auth alone for unmapped adapters lets
        // genai's `default_auth()` env-read keep working (Vertex/Together/
        // Fireworks/etc.). For built-in adapters and custom env-name
        // entries the helper returns Some and overrides as expected.
        if let Some(auth) = resolve_byok_auth(
            &overrides_guard,
            &provider_keys,
            &model_name,
            service_target.model.adapter_kind,
        ) {
            service_target.auth = auth;
        }

        Ok(service_target)
    })
}

/// Build a configured `Client` with service target resolver. Always wires
/// the resolver — even without custom `[models.X]` entries, the BYOK store
/// drives auth for every built-in adapter dispatch.
pub fn build_client(
    overrides: Arc<RwLock<ModelOverridesMap>>,
    provider_keys: Arc<RwLock<ProviderKeys>>,
) -> Client {
    let resolver = build_service_target_resolver(overrides, provider_keys);
    // Custom-provider base URLs are user-supplied, so inject a hardened HTTP
    // client for LLM dispatch (genai's default follows redirects with no
    // validation). `redirect::none()` stops a 3xx from a save-time-validated
    // public host to a private one from bypassing the SSRF check; a connect
    // timeout stops a black-holed internal target from hanging a worker. No
    // total/read timeout — streaming completions are legitimately long-running.
    let http = reqwest013::Client::builder()
        .redirect(reqwest013::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest client builds with static config");
    Client::builder()
        .with_reqwest(http)
        .with_service_target_resolver(resolver)
        .build()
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

    #[test]
    fn is_valid_model_value_accepts_all_builtin_aliases() {
        let cfg = Config::default();
        for alias in ["haiku", "sonnet", "opus", "kimi"] {
            assert!(
                cfg.is_valid_model_value(alias),
                "built-in alias `{}` should validate",
                alias
            );
        }
    }

    #[test]
    fn is_valid_model_value_accepts_namespaced_genai_name() {
        let cfg = Config::default();
        assert!(cfg.is_valid_model_value("openai::gpt-4o"));
        assert!(cfg.is_valid_model_value("anthropic::claude-opus-4-7"));
    }

    #[test]
    fn is_valid_model_value_rejects_unknown_alias() {
        let cfg = Config::default();
        assert!(!cfg.is_valid_model_value("totally-fake-alias"));
    }

    #[test]
    fn is_valid_model_value_rejects_empty_string() {
        let cfg = Config::default();
        assert!(!cfg.is_valid_model_value(""));
    }

    #[test]
    fn resolve_model_kimi_returns_namespaced_genai_name() {
        // Locks the bug: previously the per-agent dispatch path took `"kimi"`
        // raw and genai routed it to Ollama. resolve_model must produce the
        // BUILTIN_MODELS kimi.genai_name verbatim.
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("kimi"), "openai::kimi-k2.6");
    }

    #[test]
    fn resolve_model_haiku_returns_bare_genai_name() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("haiku"), "claude-haiku-4-5");
    }

    #[test]
    fn resolve_model_namespaced_passes_through() {
        let cfg = Config::default();
        assert_eq!(cfg.resolve_model("openai::gpt-4o"), "openai::gpt-4o");
    }
}

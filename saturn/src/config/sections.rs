//! Per-subsystem configuration sections embedded in [`Config`](super::Config).
//!
//! Sub-config structs and their `#[serde(default = "...")]` fns live here
//! together — serde resolves default-fn paths relative to this module.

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
    /// BYOK provider this alias dispatches against, overriding the adapter-
    /// derived slot — e.g. Moonshot via the OpenAI adapter needs its own
    /// key, not real OpenAI's.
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

    /// Visualizer SQLite file (node positions), opaque to the runtime —
    /// never parsed, just bundled on export/import so layout survives a
    /// restore; unset falls back to auto-fit. Hosted tenants default to
    /// `/data/state/viz.db`; local dev must set this explicitly.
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

    /// Default model tier when unspecified: "cheap"/"normal"/"powerful".
    #[serde(default = "default_default_model")]
    pub default_model: String,

    /// Idle timeout (seconds): terminate when no pending callbacks, no
    /// inbox messages, and inactive this long.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs: u64,
}

/// Model tier configuration — maps tier names to model values, resolved
/// via `Config::resolve_model()` (built-in ids like "claude-opus-4-8",
/// operator `[models.*]` entries, or raw genai model names).
#[derive(Debug, Clone, Deserialize)]
pub struct TiersConfig {
    #[serde(default = "default_tier_cheap")]
    pub cheap: String,
    #[serde(default = "default_tier_normal")]
    pub normal: String,
    #[serde(default = "default_tier_powerful")]
    pub powerful: String,
    /// Global default reasoning effort (off/low/medium/high/xhigh/max) for agents
    /// that don't pin one; genai no-ops it for models that can't reason.
    #[serde(default = "default_reasoning_effort")]
    pub default_reasoning_effort: String,
}

/// Tool-specific configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolsConfig {
    /// Completed turns between Tool Scout reviews; 0 disables. Canvas settings override.
    #[serde(default = "default_scout_interval_turns")]
    pub scout_interval_turns: u32,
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

    /// Paths off-limits to agent file tools and bash's working_dir;
    /// resolved to absolute paths at startup. Protects Saturn's data dir
    /// when the in-process sandbox is off. `read_upload` is exempt (it's
    /// the designated uploads-subdirectory reader).
    #[serde(default)]
    pub protected_paths: Vec<String>,

    /// Interval (seconds): floor for `expected_wait_secs` and the repeat
    /// interval between callback pings.
    #[serde(default = "default_callback_ping_interval")]
    pub callback_ping_interval_secs: u64,

    /// Maximum number of tool call rounds per agent turn before forcing a stop.
    #[serde(default = "default_max_tool_rounds")]
    pub max_tool_rounds: u32,

    /// Per-turn cap on duplicate `send_message` calls to one target —
    /// closes the runaway-loop attractor of repeatedly firing to the same
    /// inbox within a single turn.
    #[serde(default = "default_max_same_target_send_messages_per_turn")]
    pub max_same_target_send_messages_per_turn: u32,

    /// Per-turn cap on consecutive identical failing tool calls (any tool);
    /// past it the call is short-circuited so a stuck model can't burn all
    /// `max_tool_rounds` retrying one dead call.
    #[serde(default = "default_failed_call_repeat_cap")]
    pub failed_call_repeat_cap: u32,
}

/// Configuration for the bash tool.
#[derive(Debug, Clone, Deserialize)]
pub struct BashConfig {
    /// Auto-yield interval; independent of the hard timeout.
    #[serde(default = "default_bash_yield")]
    pub yield_ms: u64,
    #[serde(default = "default_shell_cap")]
    pub max_sessions: usize,
    /// Default timeout in milliseconds.
    #[serde(default = "default_bash_timeout")]
    pub default_timeout_ms: u64,

    /// Maximum allowed timeout in milliseconds.
    #[serde(default = "default_bash_max_timeout")]
    pub max_timeout_ms: u64,

    /// Default working directory (None = current directory).
    #[serde(default)]
    pub working_dir: Option<String>,

    /// If set, commands run as this user via `runuser` (Saturn process
    /// needs privilege to drop, typically root) — used where filesystem
    /// perms, not the in-process sandbox, enforce protected paths.
    #[serde(default)]
    pub user: Option<String>,

    /// File holding the pid of the guest's agent-namespace anchor. When it names
    /// a live anchor, commands join that namespace instead of dropping via
    /// `runuser`. `user` is still read, for the home directory to enter with.
    #[serde(default)]
    pub namespace_pid_file: Option<String>,

    /// Overlay root chrooted into after joining the namespace. Required for
    /// `namespace_pid_file` to take effect.
    #[serde(default)]
    pub namespace_root: Option<String>,

    /// Agent HOME inside the namespace; unset uses `user`'s passwd home.
    /// Set per canvas so each data root's agents get their own HOME.
    #[serde(default)]
    pub home: Option<String>,

    /// Home-relative directories prepended to the target user's inherited PATH.
    #[serde(default)]
    pub user_path_additions: Vec<String>,

    #[serde(default)]
    pub rtk: BashRtkConfig,

    /// Idle seconds before an agent's unkept background processes are
    /// stopped; 0 disables. Termination always stops all of them.
    #[serde(default = "default_idle_process_reap")]
    pub idle_process_reap_secs: u64,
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
    /// Fallback search provider (e.g. "tavily", "exa"); the DB-stored
    /// selection (Settings UI) takes precedence when its provider has a key.
    #[serde(default = "default_web_search_provider")]
    pub provider: String,

    /// Fallback per-provider API keys, from `[tools.web_search.keys]` TOML or
    /// `SATURN_TOOLS__WEB_SEARCH__KEYS__<PROVIDER>` env vars — DB-stored keys
    /// win over these for the same provider.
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

/// Session / auth configuration. HMAC-signs the `__Host-saturn_session` cookie
/// (must be set explicitly — startup fails loudly otherwise); shared with
/// the visualizer's collab layer so WebSocket connections authenticate
/// from the same cookie. `Debug` is custom, redacting the secret.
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

/// Tenant identity binding + edge-transit proof for hosted deployments.
/// Both unset = open single-user/dev behavior (any verified cookie is
/// auto-provisioned, no proof required). `Debug` redacts `edge_proof`.
#[cfg(feature = "hosted")]
#[derive(Clone, Default, Deserialize)]
pub struct TenantConfig {
    /// Provider-namespaced owner identity (`google:<sub>`). When set, only
    /// this identity may be auto-provisioned; other verified identities are
    /// rejected unless a users row already exists for them.
    #[serde(default)]
    pub owner: Option<String>,
    /// Shared edge<->runtime proof secret (`SATURN_TENANT__EDGE_PROOF`).
    /// When set, every `/api/v1` request must carry proof it transited the
    /// edge (header or fly-replay state); direct private-network hits 403.
    #[serde(default)]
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
    /// Charset-gate `edge_proof` at load so a bad value fails boot instead of
    /// reaching the request path. A ';'/whitespace/non-ASCII secret would
    /// panic the header compare or silently 403 the fleet (the header and
    /// fly-replay `state=` compares diverge on those bytes). No-op when unset.
    pub fn validate_edge_proof(&self) -> Result<(), String> {
        match self.edge_proof.as_deref() {
            Some(raw) => validate_edge_proof_secret(raw),
            None => Ok(()),
        }
    }
}

/// Reject an edge-transit proof secret outside `^[A-Za-z0-9_-]+$` (the shape
/// `openssl rand -hex 32` yields): empty, whitespace-padded, or any non-ASCII
/// or delimiter byte.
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

/// Credential encryption configuration. `key` derives the symmetric key
/// that encrypts-at-rest `credentials` table values; must be set via
/// `SATURN_CREDENTIALS__KEY` (startup fails loudly if missing/<32 bytes).
/// `Debug` is custom, redacting the secret.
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

/// GitHub App configuration. Agents get installation tokens scoped to
/// exactly the App's installed repos (not an OAuth App's all-or-nothing
/// `repo` scope). App identity usually comes from the self-provisioned DB
/// registration; `app_id`/`app_slug`/`private_key` are the operator-managed
/// alternative. `private_key` is redacted in `Debug` — never log this struct.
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
    /// Optional pin for the App's setup/callback URL; the request origin is
    /// used when derivable, this only covers host-rewriting proxies.
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Optional pin for the post-install redirect; request origin wins.
    #[serde(default)]
    pub post_auth_redirect: Option<String>,
    /// Base URL for github.com (the install-URL host). Overridable for tests.
    #[serde(default = "default_github_base")]
    pub github_base: String,
    /// Base URL for REST API endpoints. Defaults to GitHub; overridable for tests.
    #[serde(default = "default_github_api_base")]
    pub api_base: String,
    /// `Config::load` copies `[paths] canvas_id` here.
    #[serde(skip, default = "default_canvas_id")]
    pub canvas_id: String,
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

/// MCP integration policy: command allowlist for agent-callable
/// `create_mcp_integration`, closing the RCE vector of an agent
/// registering `command="/usr/bin/bash"` re-spawned every boot.
/// `install_common_integration` bypasses it via pre-vetted catalog entries.
#[derive(Debug, Clone, Deserialize)]
pub struct McpConfig {
    /// Paths the agent-supplied `command` must canonicalize to; a bare name
    /// resolves on `PATH`. Empty blocks agent-direct creation unless the user
    /// approves a binary in chat. Defaults to npx/uvx.
    #[serde(default = "default_mcp_command_allowlist")]
    pub command_allowlist: Vec<String>,
    /// Native mode: each entry also matches its name's resolution on `PATH`.
    #[serde(skip)]
    pub native: bool,
    /// Uploads directory, which agents can write.
    #[serde(skip)]
    pub uploads_dir: Option<String>,
}

fn default_mcp_command_allowlist() -> Vec<String> {
    vec!["/usr/bin/npx".to_string(), "/usr/local/bin/uvx".to_string()]
}

/// Per-canvas data root. When `data_root` is set, every per-canvas path
/// not configured explicitly derives from it (see `Config::load`); unset
/// keeps each path's own default.
#[derive(Debug, Clone, Deserialize)]
pub struct PathsConfig {
    #[serde(default)]
    pub data_root: Option<String>,
    /// Host-level user store (login, provider keys, OAuth, GitHub, skills
    /// catalog), shared by every canvas runtime on the host. Unset = `user.db`
    /// beside `database.path`. Never derives from `data_root`: it must sit
    /// outside every canvas root.
    #[serde(default)]
    pub user_store: Option<String>,
    /// Permanent id of this canvas (never a display name); stamps skill
    /// ownership in the shared catalog.
    #[serde(default = "default_canvas_id")]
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

/// Durable log sink: when `dir` is set, tracing also writes a daily-rolling
/// `saturn.log` there, pinned to info level (debug tool-arg dumps stay
/// stdout-only). Unset = stdout only.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct LoggingConfig {
    /// Directory for the rolling log file (e.g. `/data/state/logs`).
    #[serde(default)]
    pub dir: Option<String>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            command_allowlist: default_mcp_command_allowlist(),
            native: false,
            uploads_dir: None,
        }
    }
}

/// Skill system configuration — server-internal storage, prompt-injection
/// cap, and file-extension allowlist (see field docs).
#[derive(Debug, Clone, Deserialize)]
pub struct SkillsConfig {
    /// Master switch — false returns 503 on the skill REST surface and
    /// drops agent skill tools from the schema.
    #[serde(default = "default_skills_enabled")]
    pub enabled: bool,
    /// Server-internal storage root. Default `data/skills`. Skills live under
    /// `{dir}/<name>/SKILL.md` + optional supporting files; soft-deletes go
    /// to `{dir}/_archived/`.
    #[serde(default = "default_skills_dir")]
    pub dir: String,
    /// Total per-skill directory size cap. Safeguard against an
    /// agent or import accidentally creating a giant skill.
    #[serde(default = "default_skills_max_size_bytes")]
    pub max_skill_size_bytes: u64,
    /// Supporting file extension allowlist. `.md`/`.txt`/`.json`/`.yaml`/`.yml`
    /// by default — explicitly no executables until scripts get a security pass.
    #[serde(default = "default_skills_allowed_extensions")]
    pub allowed_file_extensions: Vec<String>,
    /// Backstop timeout for a synchronous `use_skill` call — the blocking
    /// caller's fork is force-terminated (call errors) if still pending
    /// past this many seconds. Generous; the real control is `background`.
    #[serde(default = "default_skills_sync_timeout_secs")]
    pub sync_timeout_secs: u64,
    /// Poll interval for a blocking `use_skill` caller checking its fork's
    /// spawn callback — bounds latency; each poll is one indexed PK read.
    #[serde(default = "default_skills_sync_poll_interval_ms")]
    pub sync_poll_interval_ms: u64,
    /// Skill-scout sub-config: the meta-agent that periodically reviews
    /// recent activity and proposes new skills. Stored under `[skills.scout]`.
    #[serde(default)]
    pub scout: SkillsScoutConfig,
    /// This canvas's id in the shared skills catalog. Not a `[skills]` key:
    /// `Config::load` copies `[paths] canvas_id` here.
    #[serde(skip, default = "default_canvas_id")]
    pub canvas_id: String,
}

/// Skill-scout configuration, stored under `[skills.scout]`.
#[derive(Debug, Clone, Deserialize)]
pub struct SkillsScoutConfig {
    /// Master switch for the meta-extraction agent. When false, no scout
    /// forks ever spawn regardless of `interval_turns`.
    #[serde(default = "default_scout_enabled")]
    pub enabled: bool,
    /// Default model (tier or alias) for the scout fork absent a per-agent
    /// `skill_scout_model` override; resolved via `Config::resolve_model`
    /// at fork time. Defaults to the cheap tier since the scout fires often.
    #[serde(default = "default_scout_model")]
    pub default_model: String,
    /// Fire the scout after every N completed turns per agent. Higher values
    /// = cheaper but stale; lower values = more responsive but more LLM cost.
    #[serde(default = "default_scout_interval_turns")]
    pub interval_turns: u32,
    /// Minimum attachment age before a scout may detach it (anti-thrash);
    /// user-made attachments are never scout-detachable regardless of age.
    #[serde(default = "default_scout_detach_min_age_secs")]
    pub detach_min_age_secs: u64,
}

/// Canvas-wide resource caps (currently just `max_persistent_agents`) —
/// terminate-old-to-create-new pressure guards against runaway spawning
/// (compromised agent, broken loop, recursive prompt). `enabled = false`
/// disables the gate entirely.
#[derive(Debug, Clone, Deserialize)]
pub struct LimitsConfig {
    /// Master switch for limit enforcement. When false, all caps in this
    /// struct are ignored regardless of value.
    #[serde(default = "default_limits_enabled")]
    pub enabled: bool,
    /// Max *persistent* (non-ephemeral, non-terminated) agents on the
    /// canvas at once. Ephemeral forks (`ask_agent`/schedule fires/
    /// `ask_user`) don't count — they're short-lived and unpredictable.
    #[serde(default = "default_max_persistent_agents")]
    pub max_persistent_agents: usize,
}

/// Self-host-only surfaces. The launcher sets these; the hosted tenant image
/// leaves them off, so a shared deployment never exposes a per-user
/// subscription login.
#[derive(Clone, Default, Deserialize)]
pub struct SelfhostConfig {
    #[serde(default)]
    pub managed_vm: bool,
    #[serde(default)]
    pub operator_token: Option<String>,
    /// Gates the Codex (ChatGPT subscription) OAuth routes entirely — off
    /// means the endpoints do not exist, which is how the client detects it.
    #[serde(default)]
    pub codex_oauth: bool,
    /// Agents run as the host user with no VM or namespace boundary.
    #[serde(default)]
    pub native: bool,
    /// Lets native mode start with tool approval off.
    #[serde(default)]
    pub allow_unapproved_native: bool,
    /// 0600 `KEY=value` file the launcher hands native Saturn its secrets in;
    /// read once at startup and deleted, so they never sit in the environ.
    #[serde(default)]
    pub secrets_file: Option<String>,
}

impl SelfhostConfig {
    pub fn managed_providers(&self) -> crate::db::ManagedProviders {
        crate::db::ManagedProviders {
            codex: self.codex_oauth,
        }
    }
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

/// Per-agent workspace isolation configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    /// Runtime-owned jobs; configuration clones share this manager. Never persisted.
    #[serde(skip)]
    pub shells: crate::tools::shell_sessions::ShellRuntime,
    /// Enable per-agent workspace isolation; false shares one directory.
    #[serde(default = "default_workspace_enabled")]
    pub enabled: bool,
    /// Root directory for all workspaces.
    #[serde(default = "default_workspace_root")]
    pub root: String,
    /// Opaque operator text appended to the system prompt as its own paragraph
    /// (e.g. a note that host directories are mounted at fixed absolute paths).
    /// `None` = byte-identical prompts. Set via `SATURN_WORKSPACE__MOUNTS_NOTE`.
    #[serde(default)]
    pub mounts_note: Option<String>,
    /// Host directories auto-mode treats like the workspace for file tools.
    #[serde(default)]
    pub mount_dirs: Vec<String>,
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

    /// Public base URL (no trailing slash, e.g. `https://saturn.example.com`).
    /// Required for `create_inbound_webhook` when not bound to loopback;
    /// unset + loopback `host` falls back to `http://localhost:<port>`.
    #[serde(default)]
    pub external_base_url: Option<String>,

    /// Public path prefix for this runtime (e.g. `/c/work`); `""` (default)
    /// serves today's paths. Mounts `{prefix}/api/v1` (incl. SSE),
    /// `{prefix}/webhooks/{token}` and `{prefix}/health`; unprefixed `/health`
    /// always answers so a supervisor can probe without knowing the prefix.
    #[serde(default)]
    pub path_prefix: String,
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

    /// Resolves the reachable base URL (operator-readable error if none exists).
    /// Validates scheme (http/https only, rejects e.g. `javascript:`) and
    /// rejects embedded paths so `/webhooks/<token>` always lands correctly
    /// instead of 404ing or leaking a non-http scheme into agent tool output.
    pub fn webhook_base(&self) -> Result<String, &'static str> {
        if let Some(raw) = self.external_base_url.as_deref() {
            let trimmed = raw.trim().trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(
                    "[api] external_base_url is set but empty; either remove it or supply a value like 'https://saturn.example.com'",
                );
            }
            // Scheme whitelist (case-insensitive, RFC 3986): reject
            // `javascript:`, `data:`, and scheme-less values.
            let lower = trimmed.to_ascii_lowercase();
            if !lower.starts_with("http://") && !lower.starts_with("https://") {
                return Err("[api] external_base_url must start with 'http://' or 'https://'");
            }
            // Embedded-path check: any '/' after the scheme (trailing slash
            // already stripped) means the operator embedded a path.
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

/// Context management for auto-compaction.
///
/// **Sizing invariant** (executor's mid-turn guard):
/// `(history + system_prompt + tools_def) < compact_threshold < max_tokens`.
/// A tool round can grow the prompt by ~`(N_tools × MAX_TOOL_RESPONSE_CHARS)
/// / 4`; pick `max_tokens - compact_threshold` ≥ that worst case so one
/// round can't blow the model max even when the threshold trips.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ContextConfig {
    /// Model's maximum context window in tokens.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: usize,

    /// Trigger compaction when the *full* prompt (history + system_prompt +
    /// tools_def) exceeds this token count. Must leave headroom for one
    /// tool round of growth — see the struct doc-comment's invariant.
    #[serde(default = "default_compact_threshold")]
    pub compact_threshold: usize,

    /// Token budget for recent working history after tool payload reduction.
    /// Includes existing summaries and boundary excerpts, not the new summary.
    /// `0` summarizes all history; retain room for prompt/tool/summary overhead.
    #[serde(default = "default_compact_tail_tokens")]
    pub compact_tail_tokens: usize,
}

/// Provider model-discovery endpoints; overridable so tests (and air-gapped
/// deployments) can point at a local server.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DiscoveryConfig {
    /// Anthropic Models API endpoint, paginated via `after_id`/`has_more`.
    #[serde(default = "default_anthropic_models_url")]
    pub anthropic_models_url: String,

    /// Gemini ListModels endpoint, paginated via `pageToken`/`nextPageToken`.
    #[serde(default = "default_gemini_models_url")]
    pub gemini_models_url: String,

    /// OpenAI Models API endpoint; unpaginated single list.
    #[serde(default = "default_openai_models_url")]
    pub openai_models_url: String,

    /// DeepSeek Models API endpoint; OpenAI-shaped and unpaginated.
    #[serde(default = "default_deepseek_models_url")]
    pub deepseek_models_url: String,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            anthropic_models_url: default_anthropic_models_url(),
            gemini_models_url: default_gemini_models_url(),
            openai_models_url: default_openai_models_url(),
            deepseek_models_url: default_deepseek_models_url(),
        }
    }
}

fn default_anthropic_models_url() -> String {
    "https://api.anthropic.com/v1/models".into()
}

fn default_gemini_models_url() -> String {
    "https://generativelanguage.googleapis.com/v1beta/models".into()
}

fn default_openai_models_url() -> String {
    "https://api.openai.com/v1/models".into()
}

fn default_deepseek_models_url() -> String {
    "https://api.deepseek.com/v1/models".into()
}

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
    "claude-haiku-4-5".into()
}

fn default_tier_normal() -> String {
    "kimi-k2.6".into()
}

fn default_tier_powerful() -> String {
    "claude-opus-4-8".into()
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

fn default_bash_yield() -> u64 {
    20_000
}
fn default_shell_cap() -> usize {
    64
}
fn default_idle_process_reap() -> u64 {
    1800
}
fn default_bash_timeout() -> u64 {
    900_000 // hard deadline; yielding is independent
}

fn default_bash_max_timeout() -> u64 {
    900_000 // 15 minutes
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

fn default_failed_call_repeat_cap() -> u32 {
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

fn default_skills_max_size_bytes() -> u64 {
    // 1 MiB per skill dir — safeguard against accidental giant
    // skills (e.g. pasting a long file into the body).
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
    // Backstop for a wedged fork, not a tight policy; a fork may run several
    // max-length bash calls. use_skill floors this at bash max + slack.
    3600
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

fn default_scout_detach_min_age_secs() -> u64 {
    // Anti-thrash residency: a scout can't detach an attachment younger than
    // this, so the run that attached it (or its successor) can't flip it back.
    3600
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
    // The 64K margin under the 200K default max IS the turn's output
    // reservation, and also absorbs one tool round (~5 calls × 30K chars).
    // Must match `saturn.toml`/`saturn.docker.toml`; bumping past ~170K
    // re-opens the death-loop the mid-turn guard prevents.
    136_000
}

fn default_compact_tail_tokens() -> usize {
    // 30K keeps the last ~10-20 messages intact so active train of thought
    // survives compaction; leaves ~130K under the 160K trigger for a
    // meaningful summary.
    30_000
}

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
            scout_interval_turns: default_scout_interval_turns(),
            bash: BashConfig::default(),
            read_file: ReadFileConfig::default(),
            web_search: WebSearchConfig::default(),
            sandbox: SandboxConfig::default(),
            protected_paths: Vec::new(),
            callback_ping_interval_secs: default_callback_ping_interval(),
            max_tool_rounds: default_max_tool_rounds(),
            max_same_target_send_messages_per_turn: default_max_same_target_send_messages_per_turn(
            ),
            failed_call_repeat_cap: default_failed_call_repeat_cap(),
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
            yield_ms: default_bash_yield(),
            max_sessions: default_shell_cap(),
            max_timeout_ms: default_bash_max_timeout(),
            working_dir: None,
            user: None,
            namespace_pid_file: None,
            namespace_root: None,
            home: None,
            user_path_additions: Vec::new(),
            rtk: BashRtkConfig::default(),
            idle_process_reap_secs: default_idle_process_reap(),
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
            shells: Default::default(),
            enabled: default_workspace_enabled(),
            root: default_workspace_root(),
            mounts_note: None,
            mount_dirs: Vec::new(),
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
            max_skill_size_bytes: default_skills_max_size_bytes(),
            allowed_file_extensions: default_skills_allowed_extensions(),
            sync_timeout_secs: default_skills_sync_timeout_secs(),
            sync_poll_interval_ms: default_skills_sync_poll_interval_ms(),
            scout: SkillsScoutConfig::default(),
            canvas_id: default_canvas_id(),
        }
    }
}

impl Default for SkillsScoutConfig {
    fn default() -> Self {
        Self {
            enabled: default_scout_enabled(),
            default_model: default_scout_model(),
            interval_turns: default_scout_interval_turns(),
            detach_min_age_secs: default_scout_detach_min_age_secs(),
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
            canvas_id: default_canvas_id(),
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            port: default_api_port(),
            host: default_api_host(),
            external_base_url: None,
            path_prefix: String::new(),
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

#[cfg(all(test, feature = "hosted"))]
mod tenant_tests {
    use super::*;

    const HEX32: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn edge_proof_none_is_ok() {
        assert!(TenantConfig::default().validate_edge_proof().is_ok());
    }

    #[test]
    fn edge_proof_accepts_hex_and_url_safe_chars() {
        let cfg = TenantConfig {
            owner: None,
            edge_proof: Some(HEX32.to_string()),
        };
        assert!(cfg.validate_edge_proof().is_ok());
        assert!(validate_edge_proof_secret("abc_DEF-123").is_ok());
    }

    #[test]
    fn edge_proof_rejects_semicolon() {
        assert!(validate_edge_proof_secret("abc;def").is_err());
    }

    #[test]
    fn edge_proof_rejects_whitespace() {
        assert!(validate_edge_proof_secret("  deadbeef  ").is_err());
        assert!(validate_edge_proof_secret("dead beef").is_err());
    }

    #[test]
    fn edge_proof_rejects_non_ascii() {
        assert!(validate_edge_proof_secret("caf\u{e9}1234").is_err());
    }

    #[test]
    fn edge_proof_rejects_empty() {
        assert!(validate_edge_proof_secret("").is_err());
    }
}

#[cfg(test)]
mod logging_tests {
    use super::LoggingConfig;

    #[test]
    fn logging_dir_defaults_off_and_parses_when_set() {
        assert!(LoggingConfig::default().dir.is_none());
        let cfg: LoggingConfig =
            serde_json::from_value(serde_json::json!({"dir": "/data/state/logs"})).unwrap();
        assert_eq!(cfg.dir.as_deref(), Some("/data/state/logs"));
    }
}

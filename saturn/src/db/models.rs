//! Domain models for the agent management system.
//!
//! Core entities:
//! - User: Human participant on the canvas
//! - Agent: An LLM instance with an inbox
//! - Message: Async communication between agents
//! - Callback: Tracks request/response obligations

use serde::{Deserialize, Serialize};

// =============================================================================
// User
// =============================================================================

/// A human participant on the canvas. Persistent, agent-visible identity.
/// Authentication is via a signed session cookie that carries the user id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub display_name: String,
    pub timezone: Option<String>,
    pub created_at: i64,
}

/// Raw row from users table.
#[derive(sqlx::FromRow)]
pub struct UserRow {
    pub id: String,
    pub display_name: String,
    pub timezone: Option<String>,
    pub created_at: i64,
}

// =============================================================================
// Agent
// =============================================================================

/// Lifecycle state of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,       // Waiting for messages
    Executing,  // Currently processing (prevents double-dispatch)
    Errored,    // Halted after a genai error; clears via POST /agents/:id/retry
    Terminated, // Done or expired
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Executing => "executing",
            Self::Errored => "errored",
            Self::Terminated => "terminated",
        }
    }
}

impl std::str::FromStr for AgentStatus {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "idle" => Ok(Self::Idle),
            "executing" => Ok(Self::Executing),
            "errored" => Ok(Self::Errored),
            "terminated" => Ok(Self::Terminated),
            _ => Err(()),
        }
    }
}

/// A persistent LLM instance that processes messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub title: String,              // Human-readable name
    pub role: Option<String>,       // Optional role for discovery (e.g., "researcher")
    pub workstream: Option<String>, // If set, only process messages tagged with this
    pub status: AgentStatus,
    pub last_activity: i64,               // Unix timestamp, for expiration
    pub parent_id: Option<String>,        // Who spawned this agent
    pub idle_timeout_secs: Option<i64>,   // NULL = global default, 0 = immortal
    pub system_prompt: Option<String>,    // Per-agent system prompt addendum
    pub model: Option<String>,            // Per-agent model string (NULL = default tier)
    pub reasoning_effort: Option<String>, // Per-agent effort override (NULL = global default)
    pub created_at: i64,
    pub auto_terminate_after_callback: bool, // True = terminate when spawn_callback_id is fulfilled
    pub spawn_callback_id: Option<String>,   // Which callback triggers auto-termination
    pub ephemeral_parent_id: Option<String>, // Set = ephemeral fork; the target whose history was inherited
    pub ephemeral_history_snapshot_rowid: Option<i64>, // Parent's max agent_history.rowid at fork time; bounds the inherited view
    pub error_message: Option<String>, // Set when status == Errored; cleared by POST /agents/:id/retry
    pub is_skill_scout: bool, // True = ephemeral skill-scout fork; grants the narrow create_skill carve-out
}

// =============================================================================
// GitHub App installation
// =============================================================================

/// A connected GitHub App installation, shared by all agents on this canvas.
///
/// Singleton (at most one row exists, enforced by `id = 1` DB check). No access
/// token is stored: installation tokens are minted on demand and scoped to the
/// installed repositories (see `github_app`). Only the installation id and bot
/// identity are persisted — none of it is secret, so the struct serializes and
/// debug-prints freely.
#[derive(Debug, Clone)]
pub struct GithubInstallation {
    pub installation_id: i64,
    /// Account (org/user) the App is installed on.
    pub account_login: String,
    pub account_type: Option<String>,
    pub app_slug: String,
    /// `"{app_slug}[bot]"` — git author/committer identity.
    pub bot_login: String,
    /// `{bot_login}` account id, used to build the `noreply` commit email.
    pub bot_user_id: Option<i64>,
    /// `"all"` | `"selected"` — how the user scoped the App at install time.
    pub repository_selection: Option<String>,
    /// Saturn user who completed the install.
    pub connected_by_user_id: Option<String>,
    pub created_at: i64,
}

/// GitHub App *registration* — the App identity + encrypted signing key this
/// Saturn instance authenticates as (singleton, `id = 1`). Distinct from
/// `GithubInstallation` (where the App is installed): this is *which App we are*.
/// Populated by the App-Manifest provisioning flow; absent on config/env-only
/// deployments. The `enc_*` fields are ChaCha20-Poly1305 ciphertext — decrypted
/// only at resolve time, never held in plaintext on this struct.
#[derive(Debug, Clone)]
pub struct GithubApp {
    /// Numeric GitHub App id (the JWT `iss`).
    pub app_id: i64,
    /// App slug — install URL + `{slug}[bot]` commit identity.
    pub slug: String,
    /// OAuth client id (public).
    pub client_id: Option<String>,
    /// App private key (PEM), encrypted at rest.
    pub enc_private_key: Vec<u8>,
    /// OAuth client secret, encrypted at rest (captured but unused in 4a).
    pub enc_client_secret: Option<Vec<u8>>,
    /// Webhook signing secret, encrypted at rest (captured but unused in 4a).
    pub enc_webhook_secret: Option<Vec<u8>>,
    /// How the App was provisioned: `"manifest"` | `"config"`.
    pub source: Option<String>,
    /// Account that owns the App.
    pub owner_login: Option<String>,
    /// Saturn user who provisioned it.
    pub connected_by_user_id: Option<String>,
    pub created_at: i64,
}

/// One repository in the canvas repo pool — the curated subset of installed
/// repos agents' tokens are scoped to. `id` is GitHub's stable numeric repo id;
/// `full_name` is `owner/repo`, cached for display.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GithubRepo {
    pub id: i64,
    pub full_name: String,
}

// =============================================================================
// Message
// =============================================================================

/// Type of message determines how it's processed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Standard,         // Normal message
    CallbackRequest,  // Sender expects a response
    CallbackResponse, // Response to a CallbackRequest
    CallbackFailed,   // System notification: responder terminated
    /// High-priority message that bypasses workstream filtering and signals
    /// the recipient's `InterruptMap` to interrupt any currently-executing
    /// turn. Source-agnostic — emitted by user POSTs to `/agents/{id}/priority`
    /// AND by schedule fires that interrupt time-sensitive triggers. Future
    /// emitters (stop-endpoint, fork-from notifications) will use the same
    /// type rather than proliferate per-source variants.
    Priority,
    WorkstreamInvite, // Invitation to join a workstream
    System,           // System-generated message (e.g., callback ping from dispatcher)
}

impl MessageType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::CallbackRequest => "callback_request",
            Self::CallbackResponse => "callback_response",
            Self::CallbackFailed => "callback_failed",
            Self::Priority => "priority",
            Self::WorkstreamInvite => "workstream_invite",
            Self::System => "system",
        }
    }
}

impl std::str::FromStr for MessageType {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "standard" => Self::Standard,
            "callback_request" => Self::CallbackRequest,
            "callback_response" => Self::CallbackResponse,
            "callback_failed" => Self::CallbackFailed,
            "priority" => Self::Priority,
            "workstream_invite" => Self::WorkstreamInvite,
            "system" => Self::System,
            _ => return Err(()),
        })
    }
}

// =============================================================================
// MessageSender
// =============================================================================

/// Who sent a message. Stored as `(sender_kind, sender_id)` in the DB.
/// Agents and users always have IDs; system messages do not.
///
/// JSON: `{"kind": "agent", "id": "uuid"}`, `{"kind": "user", "id": "uuid"}`,
/// or `{"kind": "system"}` (no `id` field for System).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id")]
pub enum MessageSender {
    #[serde(rename = "agent")]
    Agent(String),
    #[serde(rename = "user")]
    User(String),
    #[serde(rename = "system")]
    System,
}

impl MessageSender {
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Agent(_) => "agent",
            Self::User(_) => "user",
            Self::System => "system",
        }
    }

    pub fn id(&self) -> Option<&str> {
        match self {
            Self::Agent(id) | Self::User(id) => Some(id),
            Self::System => None,
        }
    }
}

/// A message in an agent's inbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub sender: MessageSender,
    pub to_agent: String,
    pub msg_type: MessageType,
    pub workstream: Option<String>,  // Tag for workstream filtering
    pub payload: String,             // The actual content (JSON or plain text)
    pub callback_id: Option<String>, // Links responses to requests
    pub processed: bool,
    pub created_at: i64,
    pub attachments: Option<Vec<String>>, // File paths for message attachments
}

// =============================================================================
// Callback
// =============================================================================

/// Tracks the lifecycle of a callback obligation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallbackStatus {
    Pending,   // Awaiting response
    Fulfilled, // Response received
    Failed,    // Responder terminated without responding
}

impl CallbackStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fulfilled => "fulfilled",
            Self::Failed => "failed",
        }
    }
}

impl std::str::FromStr for CallbackStatus {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "fulfilled" => Ok(Self::Fulfilled),
            "failed" => Ok(Self::Failed),
            _ => Err(()),
        }
    }
}

/// Coarse classification of what a callback IS, derived from existing fields so
/// API clients don't have to reconstruct it from `asker.kind × purpose ×
/// to_agent`. `Credential` (a `purpose` is set) and `Signal` (system asker — a
/// pure obligation) take precedence over `Ask` (carries a question) and the
/// bare `Spawn` request-callback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallbackKind {
    Ask,
    Spawn,
    Credential,
    Signal,
}

/// Which side of the callback relationship a user-scoped list query wants:
/// `Asked` = callbacks this user created; `Pending` = user-facing callbacks
/// this user can answer. Parsed once from the `?role=` query param.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackRole {
    Asked,
    Pending,
}

impl std::str::FromStr for CallbackRole {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "asked" => Ok(Self::Asked),
            "pending" => Ok(Self::Pending),
            _ => Err(()),
        }
    }
}

/// Why an agent's responder-side callbacks are being failed. Carried through
/// `db::fail_pending_obligations` so the cascade inbox-message payload and the
/// `CallbackFailed.reason` SSE wire string both match the actual lifecycle
/// event (terminate vs operator stop) instead of always claiming "terminated".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObligationFailReason {
    Terminated,
    Stopped,
}

impl ObligationFailReason {
    /// Snake-case wire form for the `CallbackFailed.reason` SSE field.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Terminated => "responder_terminated",
            Self::Stopped => "responder_stopped",
        }
    }

    /// Payload text written into the agent-asker's inbox cascade message.
    /// The asker's next turn sees this verbatim — short, declarative, and
    /// distinct enough that operators reading logs can tell the two paths apart.
    pub fn cascade_inbox_payload(&self) -> &'static str {
        match self {
            Self::Terminated => "Agent terminated without fulfilling callback obligation",
            Self::Stopped => "Agent stopped by operator without fulfilling callback obligation",
        }
    }
}

/// One question within a batched `ask_user`. A single `ask_user` tool call may
/// carry N of these; they're stored together on ONE callback (the
/// `sub_questions` column) so the user answers the whole batch at once and the
/// agent receives ONE combined response pairing each question to its answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubQuestion {
    pub question: String,
    /// Per-question choices; empty for free-form. Mirrors the scalar `options`
    /// shape so multiple-choice keeps working per question within a batch.
    #[serde(default)]
    pub options: Vec<String>,
}

/// A callback obligation: someone owes a response. `asker` carries the
/// originator identity, mirroring `MessageSender` on the messages table:
/// `Agent(id)` for `spawn_agent + request_callback`, `ask_agent`, `ask_user`;
/// `User(id)` for `POST /agents/:id/ask`; `System` for ephemeral-schedule
/// fork spawn callbacks (no inbox to deliver to — fulfillment is signal-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Callback {
    pub id: String,
    pub asker: MessageSender,
    pub to_agent: Option<String>, // Who must respond (None = the user, ask_user case)
    pub status: CallbackStatus,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub target_user_id: Option<String>, // If set, only this user can answer (ask_user targeting)
    pub question: Option<String>,       // Question text from ask_user/ask_agent
    pub options: Option<Vec<String>>,   // Choices; None if free-form
    /// Batched `ask_user`: 2+ questions answered as one unit. `Some` only when a
    /// single `ask_user` call carried multiple questions; in that case the scalar
    /// `question`/`options` are `None` (a batch can't be represented by them).
    /// `None` for single-question asks and all agent-to-agent callbacks.
    pub sub_questions: Option<Vec<SubQuestion>>,
    pub purpose: Option<String>, // CredentialPurpose::as_str() | None for plain ask_user/ask_agent
    pub purpose_ref: Option<String>, // referenced entity id (integration_id when purpose is a credential kind)
    /// Fork's response payload when the asker is a user. NULL until the fork
    /// fulfills the callback. Users don't have an inbox so we can't deliver
    /// via `messages` — `send_message` stores it here and emits
    /// `UserCallbackFulfilled` SSE.
    pub response_payload: Option<String>,
    /// Unix secs when status left `pending` (fulfilled or failed); NULL while pending.
    pub resolved_at: Option<i64>,
    /// Wire reason string when `status == failed`; NULL otherwise.
    pub fail_reason: Option<String>,
    /// The persistent target agent this callback was asked of — the responder
    /// fork's `ephemeral_parent_id` (or `to_agent` itself for a non-fork
    /// responder, NULL for user-facing callbacks). Lets clients filter "asks of
    /// agent X" without joining through forks. Populated on the by-id, unified
    /// `/callbacks`, and asked-questions surfaces; NULL on the legacy aliases.
    pub target_id: Option<String>,
    /// Derived discriminant (see `CallbackKind`).
    pub kind: CallbackKind,
}

// =============================================================================
// CredentialPurpose
// =============================================================================

/// Closed set of `Callback::purpose` values that carry a credential plaintext
/// from the user back to Saturn. Every redaction surface
/// (`api::messages::frame_ask_user_answer` for the agent-facing message,
/// `api::messages::callback_payload_log_preview` for the INFO log) routes
/// through `parse` and the variant's methods — adding a new variant here
/// fails the build until both surfaces handle it via the exhaustive matches
/// in `as_str` / `agent_history_hint`. Replaces the previous comment-only
/// "keep these two match arms in sync" contract.
///
/// Non-credential callbacks (plain `ask_user`) carry `purpose = None` and
/// never construct this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPurpose {
    /// HTTP integration: single credential per integration, substituted into
    /// the request URL or auth header at fire time.
    Integration,
    /// MCP server env-var credential. One callback (and one variant
    /// instance) per env var; the supervisor registers the server only after
    /// every env var's credential has been collected.
    Mcp,
    /// Watcher poll-command env credential.
    Watcher,
}

impl CredentialPurpose {
    /// Wire-format string persisted in `callbacks.purpose` and recognised by
    /// `handle_callback_response`'s branch checks. **Stable** — changing a
    /// value is a database-breaking migration. The `wire_format_strings_are_stable`
    /// test locks each literal explicitly; bump deliberately.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Integration => "integration_credential",
            Self::Mcp => "mcp_credential",
            Self::Watcher => "watcher_credential",
        }
    }

    /// Inverse of `as_str`. Returns `None` for any string that isn't a
    /// known credential purpose — non-credential callbacks (`None` purpose
    /// on plain `ask_user`) are filtered by the caller via
    /// `Option::and_then`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "integration_credential" => Some(Self::Integration),
            "mcp_credential" => Some(Self::Mcp),
            "watcher_credential" => Some(Self::Watcher),
            _ => None,
        }
    }

    /// The redacted answer string shown to the agent in conversation history.
    /// Distinct per variant because each substitution site (HTTP URL/header,
    /// MCP env, watcher poll env) differs and the wording helps the agent
    /// reason about *where* its credential is going to be used.
    pub fn agent_history_hint(self) -> &'static str {
        match self {
            Self::Integration => "[credential supplied; Saturn will substitute at request time]",
            Self::Mcp => {
                "[credential supplied; Saturn will inject into the MCP server's env at spawn time]"
            }
            Self::Watcher => {
                "[credential supplied; Saturn will inject into the watcher's poll_command env at \
                 poll time]"
            }
        }
    }
}

#[cfg(test)]
mod message_type_tests {
    use super::MessageType;
    use std::str::FromStr;

    /// Wire-format stability for `msg_type` literals. Bumping any of these is
    /// a database-affecting rename — existing rows would fail to parse.
    #[test]
    fn wire_format_strings_are_stable() {
        assert_eq!(MessageType::Standard.as_str(), "standard");
        assert_eq!(MessageType::CallbackRequest.as_str(), "callback_request");
        assert_eq!(MessageType::CallbackResponse.as_str(), "callback_response");
        assert_eq!(MessageType::CallbackFailed.as_str(), "callback_failed");
        assert_eq!(MessageType::Priority.as_str(), "priority");
        assert_eq!(MessageType::WorkstreamInvite.as_str(), "workstream_invite");
        assert_eq!(MessageType::System.as_str(), "system");
    }

    /// Round-trip every variant through `as_str` + `FromStr`. Catches any
    /// arm where the two halves drift (e.g., new variant added to `as_str`
    /// but not to `from_str`).
    #[test]
    fn round_trips_every_variant() {
        for v in [
            MessageType::Standard,
            MessageType::CallbackRequest,
            MessageType::CallbackResponse,
            MessageType::CallbackFailed,
            MessageType::Priority,
            MessageType::WorkstreamInvite,
            MessageType::System,
        ] {
            assert_eq!(
                MessageType::from_str(v.as_str()),
                Ok(v.clone()),
                "round-trip failed for {:?}",
                v
            );
        }
    }

    /// `user_priority` was the old wire string for `Priority` (renamed when
    /// schedule fires moved from `System` to `Priority` — source-agnostic now).
    /// The rename is a clean break: parsing the old literal must return Err so
    /// any stray reference fails loudly rather than silently routing through.
    #[test]
    fn legacy_user_priority_literal_no_longer_parses() {
        assert_eq!(MessageType::from_str("user_priority"), Err(()));
    }
}

#[cfg(test)]
mod credential_purpose_tests {
    use super::CredentialPurpose;

    /// Wire-format stability — these strings are persisted in the
    /// `callbacks.purpose` column. Changing any of them breaks every
    /// in-flight callback at upgrade time. If you must rename, ship a SQL
    /// migration that rewrites existing rows in lockstep.
    #[test]
    fn wire_format_strings_are_stable() {
        assert_eq!(
            CredentialPurpose::Integration.as_str(),
            "integration_credential"
        );
        assert_eq!(CredentialPurpose::Mcp.as_str(), "mcp_credential");
        assert_eq!(CredentialPurpose::Watcher.as_str(), "watcher_credential");
    }

    #[test]
    fn round_trips_through_as_str_and_parse() {
        for p in [
            CredentialPurpose::Integration,
            CredentialPurpose::Mcp,
            CredentialPurpose::Watcher,
        ] {
            assert_eq!(
                CredentialPurpose::parse(p.as_str()),
                Some(p),
                "round-trip failed for {:?}",
                p
            );
        }
    }

    #[test]
    fn parse_rejects_non_credential_strings() {
        assert_eq!(CredentialPurpose::parse(""), None);
        assert_eq!(CredentialPurpose::parse("ask_user"), None);
        assert_eq!(CredentialPurpose::parse("integration_credential_v2"), None);
        assert_eq!(CredentialPurpose::parse("INTEGRATION_CREDENTIAL"), None);
    }

    #[test]
    fn agent_history_hint_is_non_empty_for_every_variant() {
        for p in [
            CredentialPurpose::Integration,
            CredentialPurpose::Mcp,
            CredentialPurpose::Watcher,
        ] {
            assert!(
                !p.agent_history_hint().is_empty(),
                "hint must be non-empty for {:?}",
                p
            );
        }
    }
}

// =============================================================================
// SQL Row Structs (for sqlx::FromRow derive)
// =============================================================================

/// Raw row from agents table. Use row_to_agent() to convert to Agent.
#[derive(sqlx::FromRow)]
pub struct AgentRow {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    pub workstream: Option<String>,
    pub status: String, // TEXT, converted to AgentStatus
    pub last_activity: i64,
    pub parent_id: Option<String>,
    pub idle_timeout_secs: Option<i64>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub created_at: i64,
    pub auto_terminate_after_callback: i64, // INTEGER 0/1, converted to bool
    pub spawn_callback_id: Option<String>,
    pub ephemeral_parent_id: Option<String>,
    pub ephemeral_history_snapshot_rowid: Option<i64>,
    pub error_message: Option<String>,
    pub is_skill_scout: i64, // INTEGER 0/1, converted to bool
}

/// Raw row from messages table. Use row_to_message() to convert to Message.
#[derive(sqlx::FromRow)]
pub struct MessageRow {
    pub id: String,
    pub sender_kind: String,
    pub sender_id: Option<String>,
    pub to_agent: String,
    pub msg_type: String, // TEXT, converted to MessageType
    pub workstream: Option<String>,
    pub payload: String,
    pub callback_id: Option<String>,
    pub processed: i64, // INTEGER 0/1, converted to bool
    pub created_at: i64,
    pub attachments: Option<String>, // JSON string from DB
}

/// Raw row from callbacks table. Use row_to_callback() to convert to Callback.
#[derive(sqlx::FromRow)]
pub struct CallbackRow {
    pub id: String,
    pub sender_kind: String,
    pub sender_id: Option<String>,
    pub to_agent: Option<String>,
    pub status: String, // TEXT, converted to CallbackStatus
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    pub target_user_id: Option<String>,
    pub question: Option<String>,
    pub options: Option<String>,       // JSON array from DB
    pub sub_questions: Option<String>, // JSON array of {question, options} from DB; NULL unless batched
    pub purpose: Option<String>,
    pub purpose_ref: Option<String>,
    pub response_payload: Option<String>,
    pub resolved_at: Option<i64>,
    pub fail_reason: Option<String>,
    /// Derived (`COALESCE(agents.ephemeral_parent_id, callbacks.to_agent)`); only
    /// the JOIN-bearing queries select it, so default to NULL when absent.
    #[sqlx(default)]
    pub target_id: Option<String>,
}

// =============================================================================
// FileRead
// =============================================================================

/// Tracks a file read for optimistic concurrency in edit_file/write_file.
/// Agents must read a file before editing it, and the hash must match.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileRead {
    pub agent_id: String,
    pub file_path: String, // Normalized absolute path
    pub file_hash: String, // SHA256 of file contents at read time
    pub read_at: i64,      // Unix timestamp
}

/// Raw row from file_reads table.
#[derive(sqlx::FromRow)]
pub struct FileReadRow {
    pub agent_id: String,
    pub file_path: String,
    pub file_hash: String,
    pub read_at: i64,
}

// =============================================================================
// Effect Node
// =============================================================================

/// A server-side configuration that grants an agent a tool when connected.
/// Today: HTTP endpoints; future: schedules, inbound webhooks, MCP servers.
/// `created_by_kind` + `created_by_id` mirror `MessageSender`'s polymorphic
/// shape — only `user` and `agent` are valid here (system never creates
/// integrations).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Integration {
    pub id: String,
    pub kind: String,      // "http" | future: "schedule" | "webhook" | "mcp"
    pub node_type: String, // legacy mirror of kind for HTTP shape parity
    pub title: String,
    pub config: serde_json::Value, // kind-specific configuration
    pub discoverable: bool,
    pub scope: String,           // "self_only" | "shared" | "pending_review"
    pub created_by_kind: String, // "user" | "agent"
    pub created_by_id: String,
    pub credential_id: Option<String>, // FK to credentials.id; NULL until a credential is attached
    pub next_fire_at: Option<i64>,     // schedule kind only: next-fire epoch seconds
    pub last_fire_at: Option<i64>,     // schedule kind only: most recent fire epoch seconds
    pub created_at: i64,
    pub updated_at: i64,
}

/// Raw row from integrations table.
#[derive(sqlx::FromRow)]
pub struct IntegrationRow {
    pub id: String,
    pub kind: String,
    pub node_type: String,
    pub title: String,
    pub config: String, // JSON text from DB
    pub discoverable: i64,
    pub scope: String,
    pub created_by_kind: String,
    pub created_by_id: String,
    pub credential_id: Option<String>,
    pub next_fire_at: Option<i64>,
    pub last_fire_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A connection granting an agent access to an integration's tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentIntegration {
    pub id: String,
    pub agent_id: String,
    pub integration_id: String,
    pub created_at: i64,
}

// =============================================================================
// Skills
// =============================================================================

/// DB-indexed metadata for a Claude-Skills-compatible procedural skill.
/// The body lives on disk under `{config.skills.dir}/<name>/SKILL.md`; this
/// row carries only the searchable + system-prompt-injectable fields plus
/// provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub argument_hint: Option<String>,
    /// JSON-serialized array of tool names from `allowed-tools` frontmatter.
    /// NULL = no restriction beyond caller's permissions.
    pub allowed_tools_json: Option<String>,
    /// Path relative to `config.skills.dir`. Typically `<name>/` but kept as
    /// a field for future support of nested skill collections.
    pub source_dir: String,
    pub disable_model_invocation: bool,
    pub user_invocable: bool,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Author. Survives owner termination so the audit trail stays intact
    /// per orphan-rule A (terminated owner's skills become editable by any
    /// agent via the ACL check, but attribution is preserved).
    pub created_by_agent_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(sqlx::FromRow)]
pub struct SkillRow {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
    pub argument_hint: Option<String>,
    pub allowed_tools_json: Option<String>,
    pub source_dir: String,
    pub disable_model_invocation: i64,
    pub user_invocable: i64,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub created_by_agent_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<SkillRow> for Skill {
    fn from(r: SkillRow) -> Self {
        Self {
            name: r.name,
            description: r.description,
            when_to_use: r.when_to_use,
            argument_hint: r.argument_hint,
            allowed_tools_json: r.allowed_tools_json,
            source_dir: r.source_dir,
            disable_model_invocation: r.disable_model_invocation != 0,
            user_invocable: r.user_invocable != 0,
            model: r.model,
            effort: r.effort,
            created_by_agent_id: r.created_by_agent_id,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}

// =============================================================================
// History
// =============================================================================

/// Sort order for history entry pagination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HistoryOrder {
    #[default]
    Asc,
    Desc,
}

// =============================================================================
// Credential
// =============================================================================

/// Encrypted credential, owned by a user. Used by HTTP integrations,
/// MCP integrations, and webhook shared-secret validation.
///
/// `encrypted_value` is opaque ciphertext: redacted in `Debug`, never
/// serialized, never returned in API responses. Decryption goes through
/// `crate::credentials::decrypt`.
#[derive(Clone)]
pub struct Credential {
    pub id: String,
    pub owner_user_id: String,
    pub name: String,
    pub encrypted_value: Vec<u8>,
    pub created_at: i64,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("owner_user_id", &self.owner_user_id)
            .field("name", &self.name)
            .field(
                "encrypted_value",
                &format!("[REDACTED {} bytes]", self.encrypted_value.len()),
            )
            .field("created_at", &self.created_at)
            .finish()
    }
}

#[derive(sqlx::FromRow)]
pub struct CredentialRow {
    pub id: String,
    pub owner_user_id: String,
    pub name: String,
    pub encrypted_value: Vec<u8>,
    pub created_at: i64,
}

// =============================================================================
// Custom providers / models (end-user-defined OpenAI-compatible providers)
// =============================================================================

/// A registered custom LLM provider (hosted OpenAI-compatible gateway). The
/// API key is stored encrypted on the row and never read into this struct —
/// queries select only the non-secret columns. `has_key` for the API surface
/// is derived separately so the key bytes never leave the DB layer.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct CustomProvider {
    pub id: String,
    pub display_name: String,
    pub base_url: String,
    pub wire_protocol: String,
    pub created_at: i64,
}

/// A model exposed by a custom provider. `model_id` is the wire id sent to the
/// provider (e.g. "gpt-5.5"); `tier_hint` is a UI grouping label only, not the
/// `[tiers]` system.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct CustomModel {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub display_label: String,
    pub tier_hint: Option<String>,
    pub created_at: i64,
}

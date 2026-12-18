//! Domain models for the agent management system.

use serde::{Deserialize, Serialize};

/// Human participant on the canvas; auth via signed session cookie with id.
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

/// Lifecycle state of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,         // Waiting for messages
    Executing,    // Currently processing (prevents double-dispatch)
    Reconnecting, // Mid-turn, LLM unreachable; executor retries with backoff
    Errored,      // Halted after a genai error; clears via POST /agents/:id/retry
    Terminated,   // Done or expired
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Executing => "executing",
            Self::Reconnecting => "reconnecting",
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
            "reconnecting" => Ok(Self::Reconnecting),
            "errored" => Ok(Self::Errored),
            "terminated" => Ok(Self::Terminated),
            _ => Err(()),
        }
    }
}

/// Client crop state over the original avatar image. `x`/`y` = crop-square
/// top-left in source-image pixels; `zoom` >= 1 is the multiplier over the
/// minimum "cover" zoom (crop side = min(width, height) / zoom).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AvatarTransform {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

/// A persistent LLM instance that processes messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub title: String,              // Human-readable name
    pub role: Option<String>,       // Optional role for discovery (e.g., "researcher")
    pub workstream: Option<String>, // If set, only process messages tagged with this
    pub status: AgentStatus,
    pub last_activity: i64,             // Unix timestamp, for expiration
    pub parent_id: Option<String>,      // Who spawned this agent
    pub idle_timeout_secs: Option<i64>, // NULL = global default, 0 = immortal
    pub system_prompt: Option<String>,  // Per-agent system prompt addendum
    pub model: Option<String>, // Concrete/operator pin; NULL = default unless model_tier is set.
    /// Explicit tier binding; legacy model aliases are never reinterpreted.
    pub model_tier: Option<String>,
    // Per-agent effort override (NULL = global default)
    pub reasoning_effort: Option<String>,
    pub created_at: i64,
    // True = terminate when spawn_callback_id is fulfilled
    pub auto_terminate_after_callback: bool,
    pub spawn_callback_id: Option<String>, // Which callback triggers auto-termination
    // Set = ephemeral fork; target whose history was inherited
    pub ephemeral_parent_id: Option<String>,
    // Parent's max history rowid at fork; bounds inherited view
    pub ephemeral_history_snapshot_rowid: Option<i64>,
    // Set when status == Errored; cleared by POST /agents/:id/retry
    pub error_message: Option<String>,
    // True = ephemeral skill-scout fork; grants narrow create_skill carve-out
    pub is_skill_scout: bool,
    // Scout models: NULL inherits the canvas, @chat follows the agent, otherwise tier or id.
    #[serde(default)]
    pub skill_scout_model: Option<String>,
    #[serde(default)]
    pub skill_scout_reasoning_effort: Option<String>,
    #[serde(default)]
    pub tool_scout_model: Option<String>,
    #[serde(default)]
    pub tool_scout_reasoning_effort: Option<String>,
    #[serde(default)]
    pub approval_scout_model: Option<String>,
    #[serde(default)]
    pub approval_scout_reasoning_effort: Option<String>,
    // Cropped avatar upload path (POST /files); NULL = no picture
    #[serde(default)]
    pub avatar_path: Option<String>,
    // Original upload the crop was cut from; NULL = no picture
    #[serde(default)]
    pub avatar_source_path: Option<String>,
    // Crop state over the original; opaque to the runtime
    #[serde(default)]
    pub avatar_transform: Option<AvatarTransform>,
}

/// Connected GitHub App installation (singleton row, `id = 1`). No token is
/// stored: installation tokens are minted on demand, scoped to installed repos.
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

/// GitHub App registration — which App we authenticate as (singleton, `id =
/// 1`); distinct from `GithubInstallation` (where the App is installed).
/// `enc_*` fields are ChaCha20-Poly1305 ciphertext, decrypted only at resolve.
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
    /// OAuth client secret, encrypted at rest (currently unused).
    pub enc_client_secret: Option<Vec<u8>>,
    /// Webhook signing secret, encrypted at rest (currently unused).
    pub enc_webhook_secret: Option<Vec<u8>>,
    /// How the App was provisioned: `"manifest"` | `"config"`.
    pub source: Option<String>,
    /// Account that owns the App.
    pub owner_login: Option<String>,
    /// Saturn user who provisioned it.
    pub connected_by_user_id: Option<String>,
    pub created_at: i64,
}

/// GitHub personal access token (singleton, `id = 1`) — the advanced
/// alternative to App auth. Coexists with the App rows; `active` picks which
/// credential agents use. `enc_token` is ChaCha20-Poly1305 ciphertext.
#[derive(Debug, Clone)]
pub struct GithubPat {
    /// The PAT, encrypted at rest.
    pub enc_token: Vec<u8>,
    /// Token owner's login, validated against `GET /user` at save time.
    pub login: String,
    /// Token owner's account id (noreply commit email).
    pub user_id: Option<i64>,
    /// True = agents authenticate with the PAT; false = the App (if any).
    pub active: bool,
    /// Saturn user who saved it.
    pub connected_by_user_id: Option<String>,
    pub created_at: i64,
}

/// One repo in the canvas pool agents' tokens are scoped to. `id` is GitHub's
/// numeric repo id; `full_name` is `owner/repo`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GithubRepo {
    pub id: i64,
    pub full_name: String,
}

/// Which repositories a canvas's App installation tokens cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoPoolMode {
    /// Every repository the installation covers.
    All,
    /// The pool's repositories.
    Selected,
    /// None; each agent keeps only the repositories granted to it.
    None,
}

/// A canvas's repo pool under the current installation; `repos` is empty
/// unless the mode is `Selected`.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoScope {
    pub mode: RepoPoolMode,
    pub repos: Vec<GithubRepo>,
}

/// Conversation role of a message; orthogonal to [`Urgency`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageType {
    Standard,         // Normal message
    CallbackRequest,  // Sender expects a response
    CallbackResponse, // Response to a CallbackRequest
    CallbackFailed,   // System notification: responder terminated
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
            "workstream_invite" => Self::WorkstreamInvite,
            "system" => Self::System,
            _ => return Err(()),
        })
    }
}

/// Delivery class, orthogonal to [`MessageType`]. `Priority` messages sort
/// ahead of everything in the recipient's queue (msg_type rank breaks ties),
/// bypass workstream filtering, and signal the recipient's `InterruptMap` at
/// send. Source-agnostic: user POST, agent `send_message`, or schedule fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    #[default]
    Normal,
    Priority,
}

impl Urgency {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Priority => "priority",
        }
    }

    pub fn is_priority(&self) -> bool {
        matches!(self, Self::Priority)
    }
}

impl std::str::FromStr for Urgency {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "normal" => Self::Normal,
            "priority" => Self::Priority,
            _ => return Err(()),
        })
    }
}

/// Who sent a message; stored as `(sender_kind, sender_id)`. System has no id.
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
    pub urgency: Urgency,
    pub workstream: Option<String>,  // Tag for workstream filtering
    pub payload: String,             // The actual content (JSON or plain text)
    pub callback_id: Option<String>, // Links responses to requests
    pub processed: bool,
    pub created_at: i64,
    pub attachments: Option<Vec<String>>, // File paths for message attachments
}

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

/// Coarse classification of what a callback IS, derived from existing fields
/// (`asker.kind × purpose × to_agent`) so API clients don't reconstruct it.
/// `Credential` (purpose set) and `Signal` (system asker) take precedence
/// over `Ask` (has a question) and the bare `Spawn` request-callback.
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

/// Why an agent's responder-side callbacks are failing. Threaded through
/// `db::fail_pending_obligations` so the cascade message and SSE
/// `CallbackFailed.reason` both name the real event, not always "terminated".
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

/// One question within a batched `ask_user` call. N of these are stored on
/// ONE callback's `sub_questions` column so the user answers the whole batch
/// at once and the agent gets ONE combined response pairing question→answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubQuestion {
    pub question: String,
    /// Per-question choices; empty for free-form. Mirrors the scalar `options`
    /// shape so multiple-choice keeps working per question within a batch.
    #[serde(default)]
    pub options: Vec<String>,
}

/// A callback obligation: someone owes a response. `asker` mirrors
/// `MessageSender`: `Agent(id)` for `spawn_agent`+`request_callback`,
/// `ask_agent`, `ask_user`; `User(id)` for `POST /agents/:id/ask`; `System`
/// for ephemeral-schedule spawns (no inbox — fulfillment is signal-only).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Callback {
    pub id: String,
    pub asker: MessageSender,
    pub to_agent: Option<String>, // Who must respond (None = the user, ask_user case)
    pub status: CallbackStatus,
    pub created_at: i64,
    pub expected_wait_secs: i64,
    pub last_pinged_at: Option<i64>,
    // If set, only this user can answer (ask_user targeting)
    pub target_user_id: Option<String>,
    /// Explicit skill-fork provenance, independent of question text and titles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    pub question: Option<String>, // Question text from ask_user/ask_agent
    pub options: Option<Vec<String>>, // Choices; None if free-form
    /// Batched `ask_user` (2+ questions as one unit): `Some` only when a
    /// call carried multiple questions, in which case scalar `question`/
    /// `options` are `None`. `None` otherwise (single asks, agent callbacks).
    pub sub_questions: Option<Vec<SubQuestion>>,
    // CredentialPurpose::as_str(); None for plain ask_user/ask_agent
    pub purpose: Option<String>,
    // Referenced entity id (integration_id when purpose is a credential kind)
    pub purpose_ref: Option<String>,
    /// Fork's response payload when asker is a user (NULL until fulfilled).
    /// Users have no inbox — `send_message` stores it here and emits
    /// `UserCallbackFulfilled` SSE.
    pub response_payload: Option<String>,
    /// Unix secs when status left `pending` (fulfilled or failed); NULL while pending.
    pub resolved_at: Option<i64>,
    /// Wire reason string when `status == failed`; NULL otherwise.
    pub fail_reason: Option<String>,
    /// Persistent target this callback was asked of (fork's
    /// `ephemeral_parent_id`, or `to_agent` for non-fork responders; NULL for
    /// user-facing). Lets clients filter by target without joining forks;
    /// populated only on unified surfaces, NULL on legacy aliases.
    pub target_id: Option<String>,
    /// Derived discriminant (see `CallbackKind`).
    pub kind: CallbackKind,
}

pub const DECLINED_CREDENTIAL_ANSWER: &str = "User declined to answer.";

/// Closed set of `Callback::purpose` values carrying a credential plaintext
/// back to Saturn. Every redaction surface routes through `parse` and the
/// variant's methods — adding a variant fails the build until `as_str` and
/// `agent_history_hint` handle it exhaustively. Non-credential callbacks
/// (`purpose = None`) never construct this enum.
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
    /// Wire-format string persisted in `callbacks.purpose`, matched by
    /// `handle_callback_response`. **Stable** — changing a value is a
    /// database-breaking migration; `wire_format_strings_are_stable` locks it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Integration => "integration_credential",
            Self::Mcp => "mcp_credential",
            Self::Watcher => "watcher_credential",
        }
    }

    /// Inverse of `as_str`; `None` for unknown strings — callers filter
    /// non-credential callbacks (`purpose = None`) via `Option::and_then`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "integration_credential" => Some(Self::Integration),
            "mcp_credential" => Some(Self::Mcp),
            "watcher_credential" => Some(Self::Watcher),
            _ => None,
        }
    }

    /// Redacted answer shown to the agent in history; wording differs per
    /// variant so the agent knows where its credential is being used.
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

    /// `user_priority` is a retired wire string for the old Priority type —
    /// parsing it must return Err so a stray reference fails loudly.
    #[test]
    fn legacy_user_priority_literal_no_longer_parses() {
        assert_eq!(MessageType::from_str("user_priority"), Err(()));
    }

    /// `priority` left the msg_type enum in migration 017 — FromStr rejects
    /// it; `row_to_message` handles the legacy literal explicitly instead.
    #[test]
    fn priority_is_no_longer_a_message_type() {
        assert_eq!(MessageType::from_str("priority"), Err(()));
    }

    /// Wire-format stability + round-trip for the urgency column literals.
    #[test]
    fn urgency_wire_format_is_stable_and_round_trips() {
        use super::Urgency;
        assert_eq!(Urgency::Normal.as_str(), "normal");
        assert_eq!(Urgency::Priority.as_str(), "priority");
        assert_eq!(Urgency::default(), Urgency::Normal);
        for u in [Urgency::Normal, Urgency::Priority] {
            assert_eq!(Urgency::from_str(u.as_str()), Ok(u));
        }
    }
}

#[cfg(test)]
mod credential_purpose_tests {
    use super::CredentialPurpose;

    /// Wire-format stability: these strings persist in `callbacks.purpose`.
    /// Changing any breaks every in-flight callback at upgrade time — rename
    /// only with a SQL migration that rewrites existing rows in lockstep.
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
    /// Explicit tier binding; legacy model aliases are never reinterpreted.
    pub model_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub created_at: i64,
    pub auto_terminate_after_callback: i64, // INTEGER 0/1, converted to bool
    pub spawn_callback_id: Option<String>,
    pub ephemeral_parent_id: Option<String>,
    pub ephemeral_history_snapshot_rowid: Option<i64>,
    pub error_message: Option<String>,
    pub is_skill_scout: i64, // INTEGER 0/1, converted to bool
    pub skill_scout_model: Option<String>,
    pub skill_scout_reasoning_effort: Option<String>,
    pub tool_scout_model: Option<String>,
    pub tool_scout_reasoning_effort: Option<String>,
    pub approval_scout_model: Option<String>,
    pub approval_scout_reasoning_effort: Option<String>,
    pub avatar_path: Option<String>,
    pub avatar_source_path: Option<String>,
    pub avatar_transform: Option<String>, // JSON AvatarTransform
}

/// Dispatch-ready agent + urgency flags over its eligible unprocessed messages.
#[derive(Debug, Clone)]
pub struct ReadyAgent {
    pub agent: Agent,
    /// Has a user-sent priority message: dispatches past the concurrency cap.
    pub user_priority: bool,
}

/// Raw row for `list_ready_agents`. Use row_to_ready_agent() to convert.
#[derive(sqlx::FromRow)]
pub struct ReadyAgentRow {
    #[sqlx(flatten)]
    pub agent: AgentRow,
    pub user_priority: i64, // INTEGER 0/1, converted to bool
}

/// Raw row from messages table. Use row_to_message() to convert to Message.
#[derive(sqlx::FromRow)]
pub struct MessageRow {
    pub id: String,
    pub sender_kind: String,
    pub sender_id: Option<String>,
    pub to_agent: String,
    pub msg_type: String, // TEXT, converted to MessageType
    pub urgency: String,  // TEXT, converted to Urgency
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
    pub skill_name: Option<String>,
    pub question: Option<String>,
    pub options: Option<String>, // JSON array from DB
    // JSON array of {question, options} from DB; NULL unless batched
    pub sub_questions: Option<String>,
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

/// A server-side configuration that grants an agent a tool when connected.
/// Today: HTTP endpoints; future: schedules, inbound webhooks, MCP servers.
/// `created_by_kind`/`created_by_id` mirror `MessageSender`'s polymorphic
/// shape — only `user` and `agent` are valid here (system never creates one).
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
    // FK to credentials.id; NULL until a credential is attached
    pub credential_id: Option<String>,
    pub next_fire_at: Option<i64>, // schedule kind only: next-fire epoch seconds
    pub last_fire_at: Option<i64>, // schedule kind only: most recent fire epoch seconds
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

/// DB-indexed metadata for a Claude-Skills-compatible procedural skill. The
/// body lives on disk under `{config.skills.dir}/<name>/SKILL.md`; this row
/// carries only the searchable + system-prompt-injectable fields + provenance.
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
    /// Canvas-wide last invocation (any agent, any mode); None = never used.
    pub last_used_at: Option<i64>,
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
    pub last_used_at: Option<i64>,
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
            last_used_at: r.last_used_at,
        }
    }
}

/// Who created a skill attachment; scouts and REST users can only detach
/// within their own rules (`user` rows are user-removable only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachedBy {
    Scout,
    #[serde(rename = "self")]
    SelfAttached,
    User,
}

impl AttachedBy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Scout => "scout",
            Self::SelfAttached => "self",
            Self::User => "user",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "scout" => Some(Self::Scout),
            "self" => Some(Self::SelfAttached),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

/// One attachment row's metadata, as read by detach guards.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SkillAttachmentMeta {
    pub attached_at: i64,
    pub attached_by: String,
    pub last_used_at: Option<i64>,
    pub use_count: i64,
}

/// A skill joined with one agent's attachment row (prompt-visibility set).
#[derive(Debug, Clone, Serialize)]
pub struct AttachedSkill {
    #[serde(flatten)]
    pub skill: Skill,
    pub attached_at: i64,
    pub attached_by: AttachedBy,
    /// Per-attachment usage (this agent's invocations only).
    pub attachment_last_used_at: Option<i64>,
    pub use_count: i64,
}

#[derive(sqlx::FromRow)]
pub struct AttachedSkillRow {
    #[sqlx(flatten)]
    pub skill: SkillRow,
    pub attached_at: i64,
    pub attached_by: String,
    pub attachment_last_used_at: Option<i64>,
    pub use_count: i64,
}

impl From<AttachedSkillRow> for AttachedSkill {
    fn from(r: AttachedSkillRow) -> Self {
        Self {
            skill: r.skill.into(),
            attached_at: r.attached_at,
            // Unknown values can't exist (CHECK constraint); default defensively.
            attached_by: AttachedBy::parse(&r.attached_by).unwrap_or(AttachedBy::SelfAttached),
            attachment_last_used_at: r.attachment_last_used_at,
            use_count: r.use_count,
        }
    }
}

/// Sort order for history entry pagination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HistoryOrder {
    #[default]
    Asc,
    Desc,
}

/// Encrypted credential, owned by a user. Used by HTTP integrations, MCP
/// integrations, and webhook shared-secret validation. `encrypted_value` is
/// opaque ciphertext: redacted in `Debug`, never serialized or returned in
/// API responses. Decryption goes through `crate::credentials::decrypt`.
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
    /// Owner tag when an OAuth flow provisioned the row; `None` = user-owned.
    /// Managed rows reject edits through the custom-provider API.
    pub managed_by: Option<String>,
}

/// Non-secret view of the stored Codex OAuth credential. The refresh token
/// stays encrypted in the DB; the access token lives on the managed
/// `custom_providers` row that dispatch reads.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct CodexAuth {
    pub account_id: Option<String>,
    pub plan: Option<String>,
    pub expires_at: i64,
    pub refresh_failed: bool,
    pub updated_at: i64,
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

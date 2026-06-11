//! Executes a single agent turn.
//!
//! Flow:
//! 1. Load the next message from the agent's inbox
//! 2. Load conversation history (previous turns)
//! 3. Build a prompt with system context + history + current message
//! 4. Call the LLM with available tools
//! 5. If LLM returns tool calls, execute them and loop back to step 4
//! 6. When LLM returns no tool calls, save the turn to history
//! 7. Mark message as processed

mod message_builder;
use message_builder::*;

/// Render the system prompt as seen by a default unspecialized agent
/// (no role, no workstream, no GitHub connection). Useful for inspecting
/// what every fresh agent reads on every turn. `workspace_mode = true`
/// renders the isolated-workspace variant; `false` renders legacy mode.
/// `uploads_dir` is templated into the FILES block — pass the deployment's
/// resolved uploads path to preview the prompt that real agents see.
pub fn render_default_system_prompt(workspace_mode: bool, uploads_dir: &str) -> String {
    use crate::db::AgentStatus;
    use std::path::Path;

    let agent = Agent {
        id: "preview".into(),
        title: "preview".into(),
        role: None,
        workstream: None,
        status: AgentStatus::Idle,
        last_activity: 0,
        parent_id: None,
        idle_timeout_secs: None,
        system_prompt: None,
        model: None,
        reasoning_effort: None,
        created_at: 0,
        auto_terminate_after_callback: false,
        spawn_callback_id: None,
        ephemeral_parent_id: None,
        ephemeral_history_snapshot_rowid: None,
        error_message: None,
        is_skill_scout: false,
    };

    if workspace_mode {
        message_builder::build_system_prompt(
            &agent,
            Some(Path::new("/workspace/agents/preview")),
            Some(Path::new("/workspace/shared")),
            None,
            uploads_dir,
        )
    } else {
        message_builder::build_system_prompt(&agent, None, None, None, uploads_dir)
    }
}

use crate::config::{ContextConfig, ResolvedTiers, ToolsConfig};
use crate::context;
use crate::db::{self, Agent, GithubConnection, Integration, Message};
use crate::events::{self, SystemEvent};
use crate::tools::protected::ProtectedPaths;
use crate::tools::sandbox::SandboxPolicy;
use crate::tools::{self, ToolContext, ToolResult};
use crate::util::truncate;
use futures::StreamExt;
use genai::chat::{
    CacheControl, ChatMessage, ChatOptions, ChatRequest, ChatRole, ChatStreamEvent, ContentPart,
    MessageContent, ToolCall, ToolResponse,
};
use genai::Client;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::{broadcast, watch};
use tracing::{debug, info, warn};

/// Shared dependencies for a single agent execution.
/// Cheap to own — most fields are Arc-backed handles; the rest are small configs.
pub struct ExecutorContext {
    /// SQLite connection pool (Arc internally).
    pub pool: SqlitePool,
    /// Model identifier for LLM calls.
    pub model: Arc<String>,
    /// Resolved reasoning effort for this turn (`off`/`low`/`medium`/`high`).
    /// Applied to the chat request; genai no-ops it for non-reasoning models.
    pub reasoning_effort: Arc<String>,
    /// Tool execution settings (max rounds, timeouts, etc.).
    pub tools_config: ToolsConfig,
    /// Workspace isolation settings (needed by lifecycle::terminate to clean
    /// up per-agent worktrees when an ephemeral child auto-terminates).
    pub workspace_config: crate::config::WorkspaceConfig,
    /// MCP policy — command allowlist for the agent-callable `create_mcp_integration`.
    pub mcp_config: crate::config::McpConfig,
    /// Canvas-wide resource caps. Threaded to `ToolContext` so the
    /// `spawn_agent` tool can refuse new spawns past `max_persistent_agents`.
    pub limits_config: crate::config::LimitsConfig,
    /// Skill system config — threaded to `ToolContext` for the skill tools and
    /// consulted by the executor to decide whether to inject the SKILLS section.
    pub skills_config: crate::config::SkillsConfig,
    /// HTTP API server config — `create_inbound_webhook` reads
    /// `external_base_url` + `host`/`port` from here to mint URLs the
    /// external sender can actually reach.
    pub api_config: crate::config::ApiConfig,
    /// Context window management settings (compaction thresholds).
    pub context_config: ContextConfig,
    /// Directory path for uploaded files.
    pub uploads_dir: String,
    /// Broadcast channel for SSE events.
    pub events: broadcast::Sender<SystemEvent>,
    /// Filesystem sandbox policy for tool execution.
    pub sandbox: Arc<SandboxPolicy>,
    /// Paths that agents are forbidden to access via file tools.
    pub protected_paths: Arc<ProtectedPaths>,
    /// genai client for LLM streaming.
    pub client: Client,
    /// Resolved model tiers for spawn_agent tool. Snapshot of the live
    /// `AppState.tiers` taken at dispatch time by the dispatcher; the
    /// value won't shift mid-turn even if the settings API mutates the
    /// source-of-truth. Next turn's dispatch re-snapshots.
    pub resolved_tiers: Arc<ResolvedTiers>,
    /// Per-agent workspace directory (None = legacy shared workspace).
    pub workspace_dir: Option<std::path::PathBuf>,
    /// Shared workspace directory (None = legacy).
    pub shared_dir: Option<std::path::PathBuf>,
    /// Credential encryption key. Threaded into `ToolContext` so tools that
    /// touch credentials (`create_http_integration`, HTTP request-time auth
    /// application) have access without going through `AppState`.
    pub credential_key: Arc<crate::credentials::CredentialKey>,
    /// MCP supervisor. Threaded into `ToolContext` so
    /// `create_mcp_integration` can register servers and the `mcp_*`
    /// dispatch branch can call `supervisor.call_tool`. Cheap to clone
    /// (internally `Arc`-backed).
    pub mcp: crate::mcp::McpSupervisor,
    /// Per-agent interrupt-signaling map. Threaded through so that when a
    /// tool call triggers an auto-terminate (e.g. ephemeral fork fulfilling
    /// its spawn callback), the lifecycle path can signal the dying agent's
    /// interrupt channel — closing the gap between status flip and the
    /// executor's next pre-LLM check.
    pub interrupt_map: crate::InterruptMap,
    /// BYOK provider keys store. Read by the pre-LLM gate to verify the
    /// resolved adapter has a key set before dispatching to genai, so the
    /// agent flips to `Errored` with an actionable reason instead of
    /// getting a generic `NoAuthData` from the provider client.
    pub provider_keys: Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    /// `[models.X]` override map — same instance the resolver closure
    /// captured. Threaded into the gate so a model with a custom
    /// `api_key_env` (operator routing through a built-in adapter shape
    /// to a different provider) is not false-halted just because the
    /// matched BYOK slot is empty.
    pub models_overrides: Arc<std::sync::RwLock<crate::config::ModelOverridesMap>>,
    /// Shared skill-scout fire tracker (activity-gated per-turn counter).
    /// Cloned from the dispatcher; the post-turn hook ticks it and may dispatch
    /// a scout fork. In-memory — resets on restart by design.
    pub scout_tracker: crate::skills::scout::ScoutTracker,
    /// Per-agent freeze of the Level-1 SKILLS system-prompt section. Cloned
    /// from the dispatcher; keeps the cached prompt prefix stable when skills
    /// are authored mid-conversation. In-memory — resets on restart.
    pub skills_prompt_cache: crate::skills::prompt_cache::SkillsPromptCache,
    /// Spawn-callback ids currently awaited by a blocking (synchronous)
    /// `use_skill` caller. Threaded to `ToolContext` so `use_skill` can park
    /// itself and `send_message` can suppress the redundant inbox delivery;
    /// shared with the dispatcher, which subtracts its length from the
    /// executing count so parked callers don't consume concurrency slots.
    pub sync_parked: crate::skills::sync_wait::SyncParked,
    /// Watcher runtime handle (shared with the dispatcher + `AppState`).
    /// Threaded to `ToolContext` so `delete_watcher` can cancel a deleted
    /// watcher's in-flight poll. Cheap to clone (Arc-backed internals).
    pub watcher_runtime: crate::watcher::WatcherRuntime,
}

#[derive(Error, Debug)]
pub enum ExecutorError {
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("LLM error: {0}")]
    Llm(#[from] genai::Error),
    #[error("No message to process")]
    NoMessage,
    #[error("Tool error: {0}")]
    Tool(String),
    #[error("Compaction error: {0}")]
    Compaction(#[from] context::CompactionError),
    /// Pre-LLM gate fired: the resolved model's adapter has no captured
    /// BYOK key in `ProviderKeys`. Dispatcher catches this alongside `Llm`
    /// and routes through `halt_agent_on_llm_error` so the agent flips to
    /// `Errored` with the displayed message — UI can offer a deep link to
    /// `/settings/provider-keys`.
    #[error("No provider key set for '{adapter}' — set one in /settings/provider-keys")]
    MissingProviderKey { adapter: String },
}

/// ChatOptions for streaming: capture content, tool calls, and reasoning at
/// StreamEnd, plus the resolved reasoning effort. `effort` is the stored/global
/// value (`off`/`low`/`medium`/`high`); `off`/unparseable leaves thinking unset.
/// genai gates the effort per-model, so it's a no-op for non-reasoning models.
fn stream_chat_options(effort: &str) -> ChatOptions {
    let opts = ChatOptions::default()
        .with_capture_content(true)
        .with_capture_tool_calls(true)
        .with_capture_reasoning_content(true);
    match crate::config::parse_reasoning_effort(effort) {
        Some(e) => opts.with_reasoning_effort(e),
        None => opts,
    }
}

/// Mark a single rolling prompt-cache breakpoint on the last message so the
/// whole prefix before it (tools + system + prior history) is cached; the next
/// call reads the matching prefix and writes only the delta. One marker per
/// request keeps us well under Anthropic's 4-breakpoint limit. Empty input is
/// returned unchanged (nothing to cache). Generic: genai maps `CacheControl`
/// per provider, so no provider-specific code lives here.
fn with_tail_cache_breakpoint(mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
    if let Some(last) = messages.last_mut() {
        last.options = Some(CacheControl::Ephemeral.into());
    }
    messages
}

/// Per-tool-response character cap. Exists so a single chatty tool
/// (web_search returning a 200K-char Tavily blob, an MCP server dumping
/// 50 emails, etc.) can't single-handedly blow past the model max in one
/// round. Tools that already cap (bash at 50K, http_integration at 10K bytes,
/// read_file by line count) stay well below this and are unaffected.
///
/// **Sizing rationale:** at ~4 chars/token, 30K chars ≈ 7.5K tokens. With
/// `max_tokens=200K, compact_threshold=160K` (40K margin), one round of
/// up to 5 tool calls × 7.5K ≈ 37.5K tokens fits inside the margin so the
/// mid-turn guard catches it on the next iteration. Promoting this to a
/// config knob is fine if an agent legitimately needs more — keep the
/// invariant `MAX × N_typical_calls < (max_tokens - compact_threshold)`
/// intact.
const MAX_TOOL_RESPONSE_CHARS: usize = 30_000;

/// Truncate a tool-response payload that's grown larger than the per-tool
/// cap. Replaces the raw content with a small JSON envelope that preserves
/// the head of the response and tells the agent how to recover (narrow
/// query, paginate, etc.). The envelope itself is <500 bytes so the head
/// drives the resulting size.
/// Synthetic tool_result payload used when an operator-stop / priority
/// interrupt fires mid-tool-execution. The assistant message at the round
/// boundary already has tool_use blocks for every entry in `tool_calls`; the
/// LLM API requires a balanced tool_use ↔ tool_result pair on the next
/// prompt. This payload acts like a structured tool failure so the LLM (if
/// the agent re-dispatches after retry) can read "the tool was interrupted"
/// as a normal failure mode instead of seeing an unbalanced prompt.
///
/// Returns `None` for `Terminated`: the agent is being torn down, so there's
/// no next prompt that needs balanced tool_use ↔ tool_result, and a
/// `{"interrupted":true,"cause":"terminated"}` entry would surface as a
/// misleading tool error in the agent's final history. Parallel to
/// `InterruptCause::history_framing` returning `None` for the same cause.
fn interrupted_tool_result_payload(
    tool_name: &str,
    cause: crate::interrupt::InterruptCause,
) -> Option<String> {
    if matches!(cause, crate::interrupt::InterruptCause::Terminated) {
        return None;
    }
    Some(
        serde_json::json!({
            "error": format!("Tool '{}' was interrupted by {}", tool_name, cause.as_str()),
            "interrupted": true,
            "cause": cause.as_str(),
        })
        .to_string(),
    )
}

/// Pure check used by the pre-LLM BYOK gate. Extracted from `ExecutorContext`
/// so unit tests can lock the contract without constructing the full context
/// (which carries a SQLite pool, a genai `Client`, a sandbox policy, …).
///
/// Returns `Some(MissingProviderKey)` when the dispatch routes through a
/// BYOK slot (per `resolve_required_byok_provider`) and that slot is empty.
///
/// Returns `None` (= dispatch proceeds) when:
///   - the slot is set, OR
///   - the alias is `api_key_env`-routed (resolver's first branch wins;
///     genai surfaces unset-env as `NoAuthData` through the Llm path), OR
///   - the adapter isn't BYOK-mapped (Ollama, Together, Fireworks, Vertex,
///     etc.) — those reach genai with whatever the resolver set. For non-
///     BYOK adapters this is either ADC (Vertex), no-auth (Ollama), or an
///     env read (`default_auth()` on Together/Fireworks/etc.).
pub fn check_provider_key_required(
    model: &str,
    provider_keys: &Arc<std::sync::RwLock<crate::provider_keys::ProviderKeys>>,
    models_overrides: &crate::config::ModelOverridesMap,
) -> Option<ExecutorError> {
    use genai::adapter::AdapterKind;
    let adapter = AdapterKind::from_model(model).ok()?;
    // A DB-backed custom-provider model carries its own decrypted key
    // (`resolved_key`); a custom `api_key_env` reads from the process env.
    // Either way the dispatch does NOT route through a BYOK slot, so the gate
    // must not halt on an empty slot. Mirrors the first two branches of
    // `resolve_byok_auth` — without `resolved_key` here the gate false-halts
    // custom-provider models (OpenCode Zen/Go, etc.) whose adapter maps to
    // OpenAI but whose auth is the carried key, with "no provider key set for
    // 'openai'".
    if matches!(
        models_overrides.get(model),
        Some(ovr) if ovr.resolved_key.is_some() || ovr.api_key_env.is_some()
    ) {
        return None;
    }
    let provider = crate::config::resolve_required_byok_provider(models_overrides, model, adapter)?;
    let has_key = match provider_keys.read() {
        Ok(guard) => guard.get(provider).is_some(),
        Err(poisoned) => poisoned.into_inner().get(provider).is_some(),
    };
    if has_key {
        None
    } else {
        Some(ExecutorError::MissingProviderKey {
            adapter: provider.as_str().to_string(),
        })
    }
}

fn cap_tool_response(content: String, tool_name: &str) -> String {
    if content.len() <= MAX_TOOL_RESPONSE_CHARS {
        return content;
    }
    let original_len = content.len();
    let boundary = content
        .char_indices()
        .nth(MAX_TOOL_RESPONSE_CHARS)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let head = &content[..boundary];
    serde_json::json!({
        "truncated": true,
        "original_len": original_len,
        "tool_name": tool_name,
        "head": head,
        "note": format!(
            "Tool response exceeded {}-char cap and was truncated to protect compaction headroom. \
             Narrow your query, request a smaller page, or filter server-side to retrieve the rest.",
            MAX_TOOL_RESPONSE_CHARS
        ),
    })
    .to_string()
}

/// Per-turn dedup gate for `send_message`. Returns `Some(error_msg)` if
/// the call would exceed `cap` same-target sends in one turn; otherwise
/// bumps the counter and returns `None`. Pure function — the dispatch
/// site swaps in a synthetic `ToolResult::Error` when this returns
/// `Some`, skipping `execute_tool` entirely.
fn check_send_message_dup_cap(
    counter: &mut HashMap<String, u32>,
    tool_name: &str,
    args: &serde_json::Value,
    cap: u32,
) -> Option<String> {
    if tool_name != "send_message" {
        return None;
    }
    let to_agent = args.get("to_agent").and_then(|v| v.as_str())?;
    let key = format!("send_message:{}", to_agent);
    let count = counter.entry(key).or_insert(0);
    if *count >= cap {
        return Some(format!(
            "You have already sent {count} send_message calls to '{to_agent}' in this turn (cap: {cap}). \
             Stop sending duplicates to this target. End your turn — your messages are queued and the target \
             will process them. Further parallel sends to the same target are blocked until your next turn.",
            count = *count,
            to_agent = to_agent,
            cap = cap,
        ));
    }
    *count += 1;
    None
}

impl ExecutorContext {
    /// Execute one turn for an agent: process a single message.
    pub async fn execute(
        &self,
        agent: Agent,
        mut interrupt_rx: watch::Receiver<Option<crate::interrupt::InterruptCause>>,
    ) -> Result<(), ExecutorError> {
        info!(
            "Executing agent: {} ({}) [model={}]",
            agent.title, agent.id, self.model
        );

        // Pre-LLM BYOK gate: resolve adapter for the agent's model, look up
        // the captured key in `ProviderKeys`. If the slot is empty, fail
        // fast with a clear message — the dispatcher routes it through
        // `halt_agent_on_llm_error` so the agent transitions to `Errored`
        // with the same UX as a real provider auth failure. Catches the
        // missing-key case before genai's `NoAuthData` round-trip and
        // before the inbox message is locked, so re-dispatch after the
        // operator sets a key (and clears `Errored` via /retry) just
        // works.
        if let Some(err) = self.check_provider_key_or_error(&agent) {
            return Err(err);
        }

        let (message, user_parts, from_label) = self.fetch_message_and_setup(&agent).await?;

        let (history, token_count) =
            context::get_history_with_token_count(&self.pool, &agent.id).await?;
        let history = self
            .pre_turn_compaction(&agent.id, history, token_count)
            .await?;

        // Load the canvas-wide GitHub connection, if any. Re-fetched every turn
        // so connect/disconnect takes effect on the next message without
        // restarting the agent.
        let github = db::get_github_connection(&self.pool).await.ok().flatten();

        let mut messages = self
            .build_message_history(
                &agent,
                &message,
                user_parts,
                &from_label,
                history,
                github.as_ref(),
            )
            .await?;

        let interrupted = self
            .run_tool_loop(&agent, &mut messages, &mut interrupt_rx, github.as_ref())
            .await?;

        self.post_turn_cleanup(&agent, &message, interrupted).await
    }

    /// Pre-LLM BYOK gate. Returns `Some(MissingProviderKey)` if the model's
    /// resolved adapter has no captured key in the in-memory `ProviderKeys`
    /// store; `None` if the key is set (or the adapter is one we don't
    /// BYOK-route, like Ollama — auth doesn't apply). Pure check, no DB
    /// writes; the dispatcher's existing `Llm` error handler does the
    /// halt-and-emit work after this returns.
    fn check_provider_key_or_error(&self, agent: &Agent) -> Option<ExecutorError> {
        let overrides_guard = self
            .models_overrides
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let result =
            check_provider_key_required(self.model.as_str(), &self.provider_keys, &overrides_guard);
        drop(overrides_guard);
        if matches!(result, Some(ExecutorError::MissingProviderKey { .. })) {
            warn!(
                agent_id = %agent.id,
                model = %self.model,
                "Pre-LLM gate: no BYOK key set for adapter — halting agent"
            );
        }
        result
    }

    /// Step 1: Fetch the next message and prepare user content parts.
    /// Returns (message, user_parts, from_label) where from_label identifies the sender
    /// for history entries: "user", "system", or "<agent_id>:<title>".
    async fn fetch_message_and_setup(
        &self,
        agent: &Agent,
    ) -> Result<(Message, Vec<ContentPart>, String), ExecutorError> {
        let message = db::get_next_message(&self.pool, &agent.id, agent.workstream.as_deref())
            .await?
            .ok_or(ExecutorError::NoMessage)?;

        // Compute sender_title (for LLM "From:" line) and from_label (for history storage).
        // from_label format: "system", "user:<id>:<name>", or "<agent_id>:<title>".
        let (sender_title, from_label) = match &message.sender {
            db::MessageSender::System => ("SYSTEM".to_string(), "system".to_string()),
            db::MessageSender::User(user_id) => match db::get_user(&self.pool, user_id).await? {
                Some(u) => (
                    u.display_name.clone(),
                    format!("user:{}:{}", user_id, u.display_name),
                ),
                None => (
                    "unknown user".to_string(),
                    format!("user:{}:unknown", user_id),
                ),
            },
            db::MessageSender::Agent(agent_id) => {
                match db::get_agent(&self.pool, agent_id).await? {
                    Some(a) => {
                        let label = format!("{}:{}", agent_id, a.title);
                        (a.title, label)
                    }
                    None => ("unknown".to_string(), format!("{}:unknown", agent_id)),
                }
            }
        };
        info!(
            agent_id = %agent.id,
            message_id = %message.id,
            from = %sender_title,
            msg_type = ?message.msg_type,
            payload_preview = %truncate(&message.payload, 200),
            "Processing message"
        );
        let user_parts = build_user_content(&message, &sender_title);

        Ok((message, user_parts, from_label))
    }

    /// Step 2: Compact history if it exceeds the token threshold.
    /// Takes ownership of the pre-loaded history and returns either the
    /// compacted summary (when threshold tripped and compaction succeeded)
    /// or the original history unchanged (under threshold OR compaction
    /// failed — caller keeps making progress with what we have).
    async fn pre_turn_compaction(
        &self,
        agent_id: &str,
        history: Vec<ChatMessage>,
        token_count: usize,
    ) -> Result<Vec<ChatMessage>, ExecutorError> {
        if token_count < self.context_config.compact_threshold {
            return Ok(history);
        }

        info!(agent_id = %agent_id, tokens = token_count, "History exceeds threshold, compacting");
        events::emit(
            &self.events,
            SystemEvent::CompactionStarted {
                agent_id: agent_id.to_string(),
                token_count,
            },
        );
        match context::compact_history(
            &self.pool,
            agent_id,
            self.model.as_str(),
            &self.client,
            &self.events,
            self.context_config.compact_tail_tokens,
            Some((&history, token_count)),
        )
        .await
        {
            Ok(compacted) => {
                info!(agent_id = %agent_id, "Compaction successful");
                // The prompt prefix is busting anyway — refresh the frozen
                // SKILLS section for free on this turn.
                crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, agent_id);
                Ok(compacted)
            }
            Err(e) => {
                warn!(agent_id = %agent_id, error = %e, "Compaction failed, continuing anyway");
                Ok(history)
            }
        }
    }

    /// Step 3: Assemble the full message history for the LLM call.
    /// Includes system prompt, history (reloaded if compacted), orphan repair,
    /// and saving the current user message.
    async fn build_message_history(
        &self,
        agent: &Agent,
        message: &Message,
        user_parts: Vec<ContentPart>,
        from_label: &str,
        history: Vec<ChatMessage>,
        github: Option<&GithubConnection>,
    ) -> Result<Vec<ChatMessage>, ExecutorError> {
        let mut system_prompt = build_system_prompt(
            agent,
            self.workspace_dir.as_deref(),
            self.shared_dir.as_deref(),
            github,
            &self.uploads_dir,
        );
        if let Ok(Some(addendum)) = db::get_setting(&self.pool, "system_prompt_addendum").await {
            if !addendum.is_empty() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(&addendum);
            }
        }
        if let Some(agent_prompt) = &agent.system_prompt {
            if !agent_prompt.is_empty() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(agent_prompt);
            }
        }
        // Level 1 skill disclosure — frozen per agent so authoring a skill
        // doesn't mutate the cached system-prompt prefix (and bust the cached
        // history) mid-conversation. Rebuilt from the live skill set only at a
        // refresh boundary (`section_refresh_turns` or compaction); reused
        // verbatim otherwise. Keyed by parent for forks so the fork/target
        // prefix stays byte-identical. `browse_skills` reads the live set, so
        // on-demand discovery is never stale.
        if self.skills_config.enabled {
            use crate::skills::prompt_cache;
            let key = agent
                .ephemeral_parent_id
                .as_deref()
                .unwrap_or(&agent.id)
                .to_string();
            if prompt_cache::needs_build(
                &self.skills_prompt_cache,
                &key,
                self.skills_config.section_refresh_turns,
            ) {
                // Only store on a successful list — a transient DB error leaves
                // the prior snapshot (or none) so the next turn retries rather
                // than freezing an empty section.
                if let Ok(skills) = db::list_skills(&self.pool).await {
                    let section = message_builder::build_skills_section(
                        &skills,
                        self.skills_config.max_in_system_prompt,
                    );
                    prompt_cache::store(&self.skills_prompt_cache, &key, section);
                }
            }
            if let Some(section) = prompt_cache::cached_section(&self.skills_prompt_cache, &key) {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(&section);
            }
        }
        let mut messages = vec![ChatMessage::system(system_prompt)];
        messages.extend(history);

        let repairs = repair_orphaned_tool_calls(&mut messages);
        if repairs > 0 {
            warn!(agent_id = %agent.id, count = repairs, "Repaired orphaned tool calls in history");
        }

        // Some providers (e.g. Moonshot/Kimi) emit tool_call ids shaped like
        // `functions.<name>:<index>`, which Anthropic's API rejects because
        // its `tool_use.id` validator is `^[a-zA-Z0-9_-]+$`. When an agent
        // swaps from a permissive provider to Anthropic, the stored ids
        // would otherwise wedge the next turn. Rewrite at the load
        // boundary so storage stays raw and swapping back preserves the
        // original ids.
        // Only Anthropic rejects ids outside `^[a-zA-Z0-9_-]+$`; every other
        // provider accepts its native id shapes, so gating on the turn's
        // resolved target adapter avoids wasted rewrites and misleading
        // "cross-provider" log noise on non-Anthropic canvases.
        let target_is_anthropic = matches!(
            genai::adapter::AdapterKind::from_model(self.model.as_str()),
            Ok(genai::adapter::AdapterKind::Anthropic)
        );
        let id_rewrites = sanitize_tool_call_ids_for_provider(&mut messages, target_is_anthropic);
        if id_rewrites > 0 {
            warn!(
                agent_id = %agent.id,
                count = id_rewrites,
                "Rewrote cross-provider tool_call ids to match Anthropic's strict pattern",
            );
        }

        let already_in_history =
            db::has_history_for_message(&self.pool, &agent.id, &message.id).await?;
        if already_in_history {
            warn!(
                agent_id = %agent.id,
                message_id = %message.id,
                "Re-processing message (user message already in history from previous attempt)"
            );
        } else {
            let user_msg = ChatMessage::user(MessageContent::from_parts(user_parts));
            let filenames: Vec<String> = message
                .attachments
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|p| {
                    std::path::Path::new(p)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(p)
                        .to_string()
                })
                .collect();
            let user_msg_stripped = strip_binary_parts(&user_msg, &filenames);
            db::append_history_message(
                &self.pool,
                &agent.id,
                &user_msg_stripped,
                Some(&message.id),
                Some(from_label),
            )
            .await?;
            emit_history_entry(&self.events, &agent.id, &user_msg_stripped, from_label);
            messages.push(user_msg);
        }

        Ok(messages)
    }

    /// Build the per-turn tool catalog: builtin tools + HTTP-integration
    /// derived tools + namespaced MCP tools (`mcp_<name>_<tool>`). Also
    /// returns the snapshot of integrations attached to this agent and the
    /// dispatch map from namespaced names → `(integration_id, original_name)`
    /// used by `execute_tool`'s `mcp_*` branch.
    ///
    /// Called at turn start AND mid-turn after any integration-mutating tool
    /// (see `INTEGRATION_MUTATING_TOOLS`) — without the second call, agents
    /// would have to end the turn just to make a newly-attached integration's
    /// tools callable. With it, an agent can `attach_integration` to an existing
    /// MCP server and call `mcp_<name>_<tool>` in the same round.
    async fn build_tool_artifacts(
        &self,
        agent: &Agent,
    ) -> (
        Vec<genai::chat::Tool>,
        Vec<Integration>,
        std::collections::HashMap<String, (String, String)>,
    ) {
        let mut tools_def = tools::get_tool_definitions();
        // Track tool names already in `tools_def` so duplicates from any
        // injection path get dropped instead of poisoning the LLM call.
        // Without this, two integrations sharing a tool_name (e.g. two
        // catalog installs of the same slug under different
        // `name_prefix`) produce duplicate function definitions and the
        // OpenAI-shaped client returns 400 "function name X is
        // duplicated" every turn — unrecoverable loop. The
        // `validate_http_integration_tool_name` gate is the primary
        // prevention; this is defense in depth so a duplicate that
        // slipped in via any other path (DB-level edit, future
        // attach-existing flow, etc.) doesn't take an agent permanently
        // dark.
        let mut seen_tool_names: std::collections::HashSet<String> =
            tools_def.iter().map(|t| t.name.to_string()).collect();
        // Ephemeral forks inherit the parent's HTTP + MCP integration tool
        // suite. The spec's "killer use case" — schedule fires that dispatch
        // attached bot APIs (telegram_send_message, mcp_*), and ask_agent
        // forks answering with the target's tools — requires this. Tool
        // defs become byte-identical with the parent so prompt cache stays
        // tight. `create_ephemeral_agent` deliberately doesn't copy
        // `agent_integrations` rows; this lookup is the runtime read.
        let lookup_id = agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id);
        let injected_integrations = db::get_integrations_for_agent(&self.pool, lookup_id)
            .await
            .unwrap_or_default();
        for node in &injected_integrations {
            if let Some(tool) = tools::http_integration::derive_tool(node) {
                if !seen_tool_names.insert(tool.name.to_string()) {
                    tracing::warn!(
                        agent_id = %agent.id,
                        integration_id = %node.id,
                        integration_title = %node.title,
                        tool_name = %tool.name,
                        "duplicate tool name in agent's integration list — dropping the \
                         second; delete one of the colliding integrations to clean up"
                    );
                    continue;
                }
                tools_def.push(tool);
            }
        }
        // MCP integrations: pull the catalog snapshot from the supervisor for
        // each kind='mcp' integration. Skipped silently for integrations not
        // yet registered (status=pending_credentials/error) — those reappear
        // on the next refresh once status flips.
        let mut mcp_namespace_map: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        for integration in &injected_integrations {
            if integration.kind != "mcp" {
                continue;
            }
            let mcp_tools = match self.mcp.list_tools(&integration.id).await {
                Ok(t) => t,
                Err(_) => continue,
            };
            for t in &mcp_tools {
                let namespaced = format!("mcp_{}_{}", integration.title, t.name);
                if !seen_tool_names.insert(namespaced.clone()) {
                    tracing::warn!(
                        agent_id = %agent.id,
                        integration_id = %integration.id,
                        integration_title = %integration.title,
                        tool_name = %namespaced,
                        "duplicate MCP tool name in agent's integration list — dropping; \
                         two MCP integrations share `name`, which produces colliding \
                         `mcp_<name>_<tool>` namespaced tool names"
                    );
                    continue;
                }
                tools_def.push(crate::mcp::translate_tool_namespaced(&integration.title, t));
                mcp_namespace_map.insert(namespaced, (integration.id.clone(), t.name.to_string()));
            }
        }
        (tools_def, injected_integrations, mcp_namespace_map)
    }

    /// Step 4: Stream LLM responses and execute tool calls in a loop.
    /// Returns `(final_text, interrupted)`.
    async fn run_tool_loop(
        &self,
        agent: &Agent,
        messages: &mut Vec<ChatMessage>,
        interrupt_rx: &mut watch::Receiver<Option<crate::interrupt::InterruptCause>>,
        github: Option<&GithubConnection>,
    ) -> Result<bool, ExecutorError> {
        // Resolve at turn start; refreshed mid-turn after any tool that may
        // have mutated `agent_integrations` (see `INTEGRATION_MUTATING_TOOLS`
        // below) so newly-attached MCP / HTTP integrations become callable
        // in the SAME turn — agents don't have to call e.g. attach_integration
        // and then end the turn just to wait for re-injection.
        let (mut tools_def, mut injected_integrations, mut mcp_namespace_map) =
            self.build_tool_artifacts(agent).await;
        // Token cost of the tool definitions sent on every LLM call. Cached
        // because tool defs only mutate when an integration-mutating tool
        // runs (see refresh below), and the per-iteration check would
        // otherwise tokenize ~25 schemas every round.
        let mut tools_def_tokens = context::count_tools_def_tokens(&tools_def);
        let mut final_text = String::new();
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let send_message_dup_cap = self.tools_config.max_same_target_send_messages_per_turn;
        let mut tool_round = 0;
        // Turn-scoped counter: key = format!("send_message:{to_agent}"); value
        // = call count this turn. Closes the runaway-loop attractor where the
        // LLM, seeing N small "queued" successes, fires another N in the next
        // round and so on. Capped at `send_message_dup_cap`; over-cap calls
        // get a synthetic Error result so the LLM gets a loud stop signal.
        let mut send_message_dup_counter: HashMap<String, u32> = HashMap::new();
        // Cap mid-turn compactions per turn so a freshly-compacted history
        // that's still over the threshold (e.g., system_prompt + tools_def
        // alone exceed it) doesn't spin forever; after this many compactions
        // trip the guard in a single turn, fall back to defensive abort.
        let mut mid_turn_compactions: u32 = 0;
        const MAX_MID_TURN_COMPACTIONS: u32 = 2;
        // SSE stream batching: flush accumulated chunks to the client when either
        // threshold is reached, whichever comes first.
        const CHUNK_BATCH_SIZE: u32 = 4; // max LLM chunks to buffer before flushing
        const CHUNK_BYTE_THRESHOLD: usize = 80; // max bytes to buffer before flushing

        loop {
            tool_round += 1;
            if tool_round > max_tool_rounds {
                warn!(
                    agent_id = %agent.id,
                    max_tool_rounds,
                    "Tool call loop hit iteration limit, forcing stop"
                );
                let limit_msg = format!(
                    "Tool call limit reached ({} rounds). Stopping tool use. Summarize your progress so far.",
                    max_tool_rounds
                );
                let assistant_msg = ChatMessage::assistant(&limit_msg);
                db::append_history_message(
                    &self.pool,
                    &agent.id,
                    &assistant_msg,
                    None,
                    Some("self"),
                )
                .await?;
                emit_history_entry(&self.events, &agent.id, &assistant_msg, "self");
                break;
            }

            // Check for interrupt before starting LLM call. Cause picks the
            // framing string + the SSE wire cause. Drop the watch::Ref before
            // any await — holding it across .await is not Send. Terminations
            // (`InterruptCause::Terminated`) skip both the history-write and
            // the `AgentInterrupted` SSE emit: the agent is being torn down,
            // so a model-facing "[Turn ..." entry would be a misleading
            // tombstone in chat and the visualizer already knows the agent
            // is gone via the `agent.terminated` event.
            let cause_opt = *interrupt_rx.borrow();
            if let Some(cause) = cause_opt {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted");
                if let Some(framing) = cause.history_framing() {
                    let interrupt_msg = ChatMessage::assistant(framing);
                    db::append_history_message(
                        &self.pool,
                        &agent.id,
                        &interrupt_msg,
                        None,
                        Some("self"),
                    )
                    .await?;
                    emit_history_entry(&self.events, &agent.id, &interrupt_msg, "self");
                    events::emit(
                        &self.events,
                        SystemEvent::AgentInterrupted {
                            id: agent.id.clone(),
                            cause: cause.as_str().to_string(),
                        },
                    );
                }
                return Ok(true);
            }

            // Mid-turn compaction guard: if the prompt we'd send next
            // (messages + tools_def) is already at/over the compaction
            // threshold, compact in-line and continue the turn. The guard
            // sits between rounds — at this point the previous round's
            // assistant→tool→(maybe binary) is already saved to DB, so
            // history is in a consistent state for `compact_history` to
            // summarize. Continuing the loop with the compacted history
            // means the agent doesn't lose a turn; the next LLM call gets
            // `[system, summary]` + tools_def, which the summary's
            // "Pending Items" / "Key State" sections preserve enough
            // continuity for.
            //
            // Without in-line compaction, the alternative is end-turn-
            // and-defer to post_turn_cleanup — but `needs_compaction`
            // there checks history-only tokens (misses tools_def
            // overhead), so the post-turn check often misses the trigger
            // that fired here, and the next dispatch's pre-turn check
            // misses it for the same reason → agent ends every turn
            // immediately with no compaction ever running. That was the
            // bug the user hit.
            let prompt_tokens = context::count_history_tokens(messages) + tools_def_tokens;
            if prompt_tokens >= self.context_config.compact_threshold {
                if mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS {
                    warn!(
                        agent_id = %agent.id,
                        tool_round,
                        prompt_tokens,
                        threshold = self.context_config.compact_threshold,
                        "Mid-turn guard tripped after compaction already ran this turn; aborting defensively"
                    );
                    let abort_msg = ChatMessage::assistant(format!(
                        "[Turn ended early: prompt still at {}K tokens after in-turn compaction. \
                         The system prompt or tool schemas may exceed the threshold; ask an operator to review.]",
                        prompt_tokens / 1000
                    ));
                    db::append_history_message(
                        &self.pool,
                        &agent.id,
                        &abort_msg,
                        None,
                        Some("self"),
                    )
                    .await?;
                    emit_history_entry(&self.events, &agent.id, &abort_msg, "self");
                    break;
                }

                info!(
                    agent_id = %agent.id,
                    tool_round,
                    prompt_tokens,
                    threshold = self.context_config.compact_threshold,
                    "Mid-turn compaction guard tripped; compacting in-line"
                );
                events::emit(
                    &self.events,
                    SystemEvent::CompactionStarted {
                        agent_id: agent.id.clone(),
                        token_count: prompt_tokens,
                    },
                );
                match context::compact_history(
                    &self.pool,
                    &agent.id,
                    self.model.as_str(),
                    &self.client,
                    &self.events,
                    self.context_config.compact_tail_tokens,
                    None,
                )
                .await
                {
                    Ok(compacted) => {
                        // Replace `messages` with [system_prompt,
                        // ...compacted]. The system prompt sits at index 0
                        // (placed by build_message_history); preserve it
                        // and drop everything after.
                        let system_msg = messages.first().cloned();
                        messages.clear();
                        if let Some(sys) = system_msg {
                            messages.push(sys);
                        }
                        messages.extend(compacted);
                        mid_turn_compactions += 1;
                        // History prefix rewritten — let the frozen SKILLS
                        // section refresh on the next turn's prompt build.
                        crate::skills::prompt_cache::invalidate(
                            &self.skills_prompt_cache,
                            &agent.id,
                        );
                        info!(
                            agent_id = %agent.id,
                            new_message_count = messages.len(),
                            "Mid-turn compaction successful; continuing turn"
                        );
                        // Fall through to the LLM call with the new history.
                    }
                    Err(e) => {
                        warn!(
                            agent_id = %agent.id,
                            error = %e,
                            "Mid-turn compaction failed; ending turn defensively"
                        );
                        let abort_msg = ChatMessage::assistant(format!(
                            "[Turn ended early: prompt at {}K tokens hit compaction threshold but in-turn compaction failed ({}). \
                             Will retry compaction before next message.]",
                            prompt_tokens / 1000, e
                        ));
                        db::append_history_message(
                            &self.pool,
                            &agent.id,
                            &abort_msg,
                            None,
                            Some("self"),
                        )
                        .await?;
                        emit_history_entry(&self.events, &agent.id, &abort_msg, "self");
                        break;
                    }
                }
            }

            // Build a fresh ChatRequest each iteration. Mark a rolling cache
            // breakpoint on the last message so the whole prefix (tools +
            // system + history up to here) caches; the next call reads it and
            // writes only the newly-appended delta. Set on the clone, never the
            // persistent `messages` vec, so markers don't accumulate across
            // tool-loop rounds. Provider-agnostic — genai maps CacheControl per
            // adapter (Anthropic content-part, OpenAI retention, others ignore).
            let chat_req = ChatRequest::new(with_tail_cache_breakpoint(messages.clone()))
                .with_tools(tools_def.clone());
            let options = stream_chat_options(&self.reasoning_effort);

            // Phase A: Establish the stream connection (race against interrupt).
            // `biased;` makes select! poll branches in source order, so a
            // ready stream-result wins same-tick contention against an
            // interrupt — without it, an unbiased select! can drop an
            // already-resolved result when both branches are ready.
            let stream_response = tokio::select! {
                biased;
                result = self.client.exec_chat_stream(self.model.as_str(), chat_req, Some(&options)) => result?,
                _ = interrupt_rx.changed() => {
                    // Copy the value out so the Ref doesn't span the awaits
                    // below. `signal` is the only writer and always sends
                    // `Some(_)`; expect locks that invariant — a future caller
                    // that sends `None` would surface as a clear panic, not
                    // silent miscategorization.
                    let cause = (*interrupt_rx.borrow())
                        .expect("interrupt::signal must always send Some(cause)");
                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "LLM stream connection interrupted");
                    if let Some(framing) = cause.history_framing() {
                        let interrupt_msg = ChatMessage::assistant(framing);
                        db::append_history_message(&self.pool, &agent.id, &interrupt_msg, None, Some("self")).await?;
                        emit_history_entry(&self.events, &agent.id, &interrupt_msg, "self");
                        events::emit(&self.events, SystemEvent::AgentInterrupted {
                            id: agent.id.clone(),
                            cause: cause.as_str().to_string(),
                        });
                    }
                    return Ok(true);
                }
            };

            // Phase B: Consume stream chunks with per-chunk interrupt check and SSE emission.
            let mut stream = stream_response.stream;
            let mut stream_end = None;
            let mut chunk_buffer = String::new();
            let mut chunk_count: u32 = 0;
            // Parallel buffer for reasoning/thinking deltas, batched + emitted
            // on its own `agent.reasoning_chunk` channel so the UI can show live
            // thinking distinctly from the answer.
            let mut reasoning_buffer = String::new();
            let mut reasoning_count: u32 = 0;
            let mut interrupted = false;

            loop {
                // Check interrupt before awaiting next chunk
                let cause_opt = *interrupt_rx.borrow();
                if let Some(cause) = cause_opt {
                    info!(agent_id = %agent.id, tool_round, cause = ?cause, "Stream interrupted");
                    self.flush_and_end_stream(&agent.id, &mut chunk_buffer, &mut reasoning_buffer);
                    if let Some(framing) = cause.history_framing() {
                        let interrupt_msg = ChatMessage::assistant(framing);
                        db::append_history_message(
                            &self.pool,
                            &agent.id,
                            &interrupt_msg,
                            None,
                            Some("self"),
                        )
                        .await?;
                        emit_history_entry(&self.events, &agent.id, &interrupt_msg, "self");
                        events::emit(
                            &self.events,
                            SystemEvent::AgentInterrupted {
                                id: agent.id.clone(),
                                cause: cause.as_str().to_string(),
                            },
                        );
                    }
                    interrupted = true;
                    break;
                }

                match stream.next().await {
                    Some(Ok(ChatStreamEvent::Chunk(chunk))) => {
                        chunk_buffer.push_str(&chunk.content);
                        chunk_count += 1;
                        if chunk_count >= CHUNK_BATCH_SIZE
                            || chunk_buffer.len() >= CHUNK_BYTE_THRESHOLD
                        {
                            events::emit(
                                &self.events,
                                SystemEvent::AgentStreamChunk {
                                    agent_id: agent.id.clone(),
                                    content: std::mem::take(&mut chunk_buffer),
                                },
                            );
                            chunk_count = 0;
                        }
                    }
                    Some(Ok(ChatStreamEvent::ReasoningChunk(chunk))) => {
                        reasoning_buffer.push_str(&chunk.content);
                        reasoning_count += 1;
                        if reasoning_count >= CHUNK_BATCH_SIZE
                            || reasoning_buffer.len() >= CHUNK_BYTE_THRESHOLD
                        {
                            events::emit(
                                &self.events,
                                SystemEvent::AgentReasoningChunk {
                                    agent_id: agent.id.clone(),
                                    content: std::mem::take(&mut reasoning_buffer),
                                },
                            );
                            reasoning_count = 0;
                        }
                    }
                    Some(Ok(ChatStreamEvent::End(end))) => {
                        self.flush_and_end_stream(
                            &agent.id,
                            &mut chunk_buffer,
                            &mut reasoning_buffer,
                        );
                        stream_end = Some(end);
                        break;
                    }
                    Some(Ok(_)) => {} // Start, ToolCallChunk, ThoughtSignatureChunk — captured by genai
                    Some(Err(e)) => {
                        self.flush_and_end_stream(
                            &agent.id,
                            &mut chunk_buffer,
                            &mut reasoning_buffer,
                        );
                        return Err(ExecutorError::Llm(e));
                    }
                    None => {
                        // Stream ended without End event
                        self.flush_and_end_stream(
                            &agent.id,
                            &mut chunk_buffer,
                            &mut reasoning_buffer,
                        );
                        break;
                    }
                }
            }

            // If interrupted during stream consumption, exit the tool loop
            if interrupted {
                return Ok(true);
            }

            // Phase C: Extract final content from StreamEnd.
            final_text.clear();

            let stream_end = match stream_end {
                Some(end) => end,
                None => {
                    warn!(agent_id = %agent.id, "Stream ended without StreamEnd event");
                    break;
                }
            };

            let reasoning_content = stream_end.captured_reasoning_content.clone();
            if let Some(text) = stream_end.captured_first_text() {
                if !text.is_empty() {
                    final_text = text.to_string();
                    info!("[{}] {}", agent.title, final_text);
                }
            }

            let tool_calls = stream_end.captured_into_tool_calls().unwrap_or_default();

            // No tool calls = LLM is done with this message
            if tool_calls.is_empty() {
                // Save final assistant response (text + reasoning, no tools).
                // Must attach reasoning_content here too — the tool-call branch
                // below does it via build_assistant_message_with_tools_and_reasoning,
                // but a plain ChatMessage::assistant() would silently drop the
                // captured thinking for pure-chat turns (the common case).
                if !final_text.is_empty() || reasoning_content.is_some() {
                    let assistant_msg = build_assistant_message_with_tools_and_reasoning(
                        &final_text,
                        Vec::new(),
                        reasoning_content,
                    );
                    db::append_history_message(
                        &self.pool,
                        &agent.id,
                        &assistant_msg,
                        None,
                        Some("self"),
                    )
                    .await?;
                    emit_history_entry(&self.events, &agent.id, &assistant_msg, "self");
                }
                break;
            }

            // Record substantive work for the skill scout's activity gate —
            // this turn issued ≥1 tool call. Persistent agents only; recording
            // ephemeral fork ids would leak the in-memory tracker.
            if agent.ephemeral_parent_id.is_none() {
                crate::skills::scout::note_activity(&self.scout_tracker, &agent.id);
            }

            // Save assistant message with tool_use blocks (include reasoning for history)
            let assistant_msg = build_assistant_message_with_tools_and_reasoning(
                &final_text,
                tool_calls.clone(),
                reasoning_content,
            );
            db::append_history_message(&self.pool, &agent.id, &assistant_msg, None, Some("self"))
                .await?;
            emit_history_entry(&self.events, &agent.id, &assistant_msg, "self");

            // Execute each tool and collect responses
            let tool_ctx = ToolContext {
                pool: &self.pool,
                agent_id: &agent.id,
                config: &self.tools_config,
                workspace: &self.workspace_config,
                limits: &self.limits_config,
                skills: &self.skills_config,
                mcp_config: &self.mcp_config,
                api: &self.api_config,
                events: &self.events,
                sandbox: &self.sandbox,
                protected_paths: &self.protected_paths,
                uploads_dir: &self.uploads_dir,
                injected_integrations: &injected_integrations,
                resolved_tiers: &self.resolved_tiers,
                workspace_dir: self.workspace_dir.as_deref(),
                shared_dir: self.shared_dir.as_deref(),
                github,
                credential_key: &self.credential_key,
                mcp: &self.mcp,
                mcp_namespace_map: &mcp_namespace_map,
                ephemeral_parent_id: agent.ephemeral_parent_id.as_deref(),
                is_skill_scout: agent.is_skill_scout,
                interrupt_map: &self.interrupt_map,
                sync_parked: &self.sync_parked,
                watcher_runtime: &self.watcher_runtime,
            };
            let mut tool_responses = Vec::new();
            let mut pending_binary_parts: Vec<ContentPart> = Vec::new();
            let mut pending_binary_paths: Vec<String> = Vec::new();
            // Set if the tool loop is broken by an operator-stop / priority
            // interrupt. The post-loop block writes the framing message and
            // emits AgentInterrupted using this cause.
            let mut tool_loop_interrupted: Option<crate::interrupt::InterruptCause> = None;

            for (idx, call) in tool_calls.iter().enumerate() {
                // Inter-call interrupt check: catches an interrupt that
                // landed between two tool calls (no `execute_tool` in
                // flight yet) so we don't kick off the next tool just to
                // bail mid-execution. For terminations (`Terminated` cause)
                // we skip the synthetic tool_result writes — the agent is
                // dying, there's no next prompt to need balanced tool_use ↔
                // tool_result, and a `{"interrupted":"...","cause":"terminated"}`
                // entry would surface as a misleading tool error in the
                // agent's final history. Same "clean cut" principle as the
                // history-framing skip at the post-loop interrupt site.
                let pre_cause = *interrupt_rx.borrow();
                if let Some(cause) = pre_cause {
                    tool_loop_interrupted = Some(cause);
                    for remaining in &tool_calls[idx..] {
                        if let Some(payload) =
                            interrupted_tool_result_payload(&remaining.fn_name, cause)
                        {
                            tool_responses
                                .push(ToolResponse::new(remaining.call_id.clone(), payload));
                        }
                    }
                    break;
                }

                debug!(
                    "Tool: {} args: {}",
                    call.fn_name,
                    redact_tool_args(&call.fn_arguments)
                );

                let result = if let Some(err) = check_send_message_dup_cap(
                    &mut send_message_dup_counter,
                    &call.fn_name,
                    &call.fn_arguments,
                    send_message_dup_cap,
                ) {
                    ToolResult::Error(err)
                } else {
                    // Wrap execute_tool against the interrupt channel so a
                    // long-running bash / HTTP integration doesn't pin the
                    // executor past the operator's Stop click. Dropping the
                    // tool future cancels it: `kill_on_drop` on the bash
                    // spawn kills the OS process; HTTP-integration
                    // `reqwest` calls drop the connection.
                    //
                    // `biased;` gives tool-completion priority over a
                    // same-tick interrupt — an unbiased select! could drop
                    // an instant-return tool's ToolResult and replace it
                    // with a synthetic "interrupted" payload even though
                    // the tool fully ran and committed side effects.
                    //
                    // At-most-once contract: dropping a Future in the
                    // middle of a multi-DB-write tool (spawn_agent,
                    // send_message+callback, create_* integration tools)
                    // can leave partially-committed state visible. The
                    // synthetic tool_result tells the LLM the call was
                    // interrupted, but the partial DB writes persist.
                    // Operator accepts this when hitting Stop; documented
                    // as a follow-on for transactional tool handlers.
                    tokio::select! {
                        biased;
                        r = tools::execute_tool(&tool_ctx, &call.fn_name, &call.fn_arguments) => r,
                        _ = interrupt_rx.changed() => {
                            let cause = (*interrupt_rx.borrow())
                                .expect("interrupt::signal must always send Some(cause)");
                            tool_loop_interrupted = Some(cause);
                            // Synthetic tool_results for the in-flight call
                            // + every un-started remaining call. The
                            // assistant message at line 884 already has
                            // tool_use blocks for ALL of these; the LLM API
                            // requires balanced tool_use ↔ tool_result so
                            // the next prompt (if any) doesn't error.
                            // Skipped for `Terminated`: no next prompt and
                            // the synthetic entries would surface as
                            // misleading tool errors in the agent's final
                            // history (see the pre-call check above).
                            for remaining in &tool_calls[idx..] {
                                if let Some(payload) =
                                    interrupted_tool_result_payload(&remaining.fn_name, cause)
                                {
                                    tool_responses.push(ToolResponse::new(
                                        remaining.call_id.clone(),
                                        payload,
                                    ));
                                }
                            }
                            break;
                        }
                    }
                };
                let content = match &result {
                    ToolResult::Success(v) => {
                        let s = v.to_string();
                        debug!("Tool result: {} -> ok ({}B)", call.fn_name, s.len());
                        s
                    }
                    ToolResult::SuccessWithBinary(v, parts) => {
                        // Extract filename from tool result path for history placeholders
                        let path = v
                            .get("path")
                            .and_then(|p| p.as_str())
                            .or_else(|| v.get("filename").and_then(|p| p.as_str()))
                            .unwrap_or("unknown");
                        let filename = std::path::Path::new(path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or(path);
                        for _ in 0..parts.len() {
                            pending_binary_paths.push(filename.to_string());
                        }
                        pending_binary_parts.extend(parts.clone());
                        let s = v.to_string();
                        debug!(
                            "Tool result: {} -> ok+binary ({}B, {} parts)",
                            call.fn_name,
                            s.len(),
                            parts.len()
                        );
                        s
                    }
                    ToolResult::Error(e) => {
                        warn!("Tool result: {} -> ERROR: {}", call.fn_name, e);
                        serde_json::json!({"error": e.to_string()}).to_string()
                    }
                };

                let content = cap_tool_response(content, &call.fn_name);
                tool_responses.push(ToolResponse::new(call.call_id.clone(), content));
            }

            // Save tool results message (includes synthetic "interrupted"
            // entries when tool_loop_interrupted is set — keeps the
            // tool_use ↔ tool_result balance for the next prompt).
            let tool_msg = build_tool_results_message(tool_responses.clone());
            db::append_history_message(&self.pool, &agent.id, &tool_msg, None, Some("self"))
                .await?;
            emit_history_entry(&self.events, &agent.id, &tool_msg, "self");

            // Tool loop was interrupted mid-execution: persist the
            // round-end framing message, emit AgentInterrupted, and end the
            // turn. Mirrors the three existing interrupt-check sites at
            // pre-LLM (~597) / stream-connect (~742) / per-chunk (~763).
            // Terminations skip the history-write + SSE emit (see those
            // sites for the full reasoning).
            if let Some(cause) = tool_loop_interrupted {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Tool execution interrupted");
                if let Some(framing) = cause.history_framing() {
                    let interrupt_msg = ChatMessage::assistant(framing);
                    db::append_history_message(
                        &self.pool,
                        &agent.id,
                        &interrupt_msg,
                        None,
                        Some("self"),
                    )
                    .await?;
                    emit_history_entry(&self.events, &agent.id, &interrupt_msg, "self");
                    events::emit(
                        &self.events,
                        SystemEvent::AgentInterrupted {
                            id: agent.id.clone(),
                            cause: cause.as_str().to_string(),
                        },
                    );
                }
                return Ok(true);
            }

            // If tools returned binary content, inject as a user message so the LLM can see it.
            // This is a genai workaround: Binary content parts are only serialized for user-role
            // messages, so we fake a user message. We persist it to DB (for history reload) but
            // do NOT emit an SSE event — the visualizer doesn't need to see this internal plumbing.
            let binary_msg = if !pending_binary_parts.is_empty() {
                let msg = ChatMessage::user(MessageContent::from_parts(pending_binary_parts));
                let msg_stripped = strip_binary_parts(&msg, &pending_binary_paths);
                db::append_history_message(
                    &self.pool,
                    &agent.id,
                    &msg_stripped,
                    None,
                    Some("self"),
                )
                .await?;
                Some(msg)
            } else {
                None
            };

            // Append new messages for the next iteration.
            // Order matters: assistant(tool_calls) → tool(responses) → user(binary)
            messages.push(assistant_msg);
            for tr in tool_responses {
                messages.push(ChatMessage::from(tr));
            }
            if let Some(msg) = binary_msg {
                messages.push(msg);
            }

            // Mid-turn refresh: if any tool the agent just called is in the
            // integration-mutating set, rebuild `tools_def` /
            // `injected_integrations` / `mcp_namespace_map` so newly-attached
            // tools become callable in the SAME turn (no end-turn-and-wait
            // dance for the agent). Skipping the rebuild when nothing
            // mutated keeps the hot path on a 0-cost branch.
            //
            // Why a name-allowlist rather than always-rebuild: rebuild costs
            // one DB query + one read-lock-and-clone per registered MCP
            // integration. Cheap, but not free; gating on tool name keeps
            // the steady state (most rounds don't touch integrations) on the
            // fast path.
            const INTEGRATION_MUTATING_TOOLS: &[&str] = &[
                "create_http_integration",
                "update_http_integration",
                "delete_http_integration",
                "create_inbound_webhook",
                "create_mcp_integration",
                "create_schedule",
                "attach_integration",
                "delete_schedule",
                "update_schedule",
            ];
            let any_mutated = tool_calls
                .iter()
                .any(|c| INTEGRATION_MUTATING_TOOLS.contains(&c.fn_name.as_str()));
            if any_mutated {
                let (new_tools_def, new_injected, new_map) = self.build_tool_artifacts(agent).await;
                tools_def = new_tools_def;
                injected_integrations = new_injected;
                mcp_namespace_map = new_map;
                tools_def_tokens = context::count_tools_def_tokens(&tools_def);
                debug!(
                    agent_id = %agent.id,
                    "tool catalog refreshed mid-turn (integration-mutating tool was called)"
                );
            }
        }

        Ok(false)
    }

    /// Step 5: Mark message processed, emit events, and run post-turn compaction.
    async fn post_turn_cleanup(
        &self,
        agent: &Agent,
        message: &Message,
        interrupted: bool,
    ) -> Result<(), ExecutorError> {
        db::mark_message_processed(&self.pool, &message.id).await?;
        events::emit(
            &self.events,
            SystemEvent::MessageProcessed {
                id: message.id.clone(),
                agent_id: agent.id.clone(),
            },
        );

        if interrupted {
            info!(agent_id = %agent.id, message_id = %message.id, "Interrupted message marked processed");
            return Ok(());
        }

        info!("Agent {} finished message {}", agent.id, message.id);

        // Post-turn compaction — compact now so the NEXT message doesn't wait
        let (history, token_count) =
            context::get_history_with_token_count(&self.pool, &agent.id).await?;
        if token_count >= self.context_config.compact_threshold {
            info!(agent_id = %agent.id, tokens = token_count, "Post-turn compaction triggered");
            events::emit(
                &self.events,
                SystemEvent::CompactionStarted {
                    agent_id: agent.id.clone(),
                    token_count,
                },
            );
            match context::compact_history(
                &self.pool,
                &agent.id,
                self.model.as_str(),
                &self.client,
                &self.events,
                self.context_config.compact_tail_tokens,
                Some((&history, token_count)),
            )
            .await
            {
                Ok(_) => {
                    info!(agent_id = %agent.id, "Post-turn compaction successful");
                    // Prefix rewritten — refresh the frozen SKILLS section next turn.
                    crate::skills::prompt_cache::invalidate(&self.skills_prompt_cache, &agent.id);
                }
                Err(e) => {
                    warn!(agent_id = %agent.id, error = %e, "Post-turn compaction failed");
                }
            }
        }

        // Skill scout: opportunistically review recent work and maybe author a
        // skill. Runs AFTER compaction so the scout's snapshot reflects the
        // compacted history. Persistent agents only; the spawn is a few DB
        // inserts — the scout fork itself runs later via the dispatcher.
        self.maybe_fire_skill_scout(agent).await;

        Ok(())
    }

    /// Activity-gated skill-scout fire. No-op unless: persistent agent, skills
    /// + scout enabled, interval reached with substantive work since the last
    /// fire, and no scout already live for this parent (overlap-skip).
    async fn maybe_fire_skill_scout(&self, agent: &Agent) {
        if agent.ephemeral_parent_id.is_some() {
            return; // no scout-of-fork
        }
        if !self.skills_config.enabled || !self.skills_config.scout.enabled {
            return;
        }
        let interval = self.skills_config.scout.interval_turns as u32;
        if !crate::skills::scout::tick(&self.scout_tracker, &agent.id, interval) {
            return;
        }
        match db::has_live_skill_scout(&self.pool, &agent.id).await {
            Ok(true) => {
                debug!(agent_id = %agent.id, "skill scout: one already live, skipping fire");
                return;
            }
            Ok(false) => {}
            Err(e) => {
                warn!(agent_id = %agent.id, error = %e, "skill scout: live-check failed, skipping");
                return;
            }
        }
        let model = self.resolve_scout_model(agent).await;
        match crate::skills::scout::spawn_scout_fork(
            &self.pool,
            &self.events,
            &self.interrupt_map,
            &self.workspace_config,
            agent,
            model.as_deref(),
            self.tools_config.callback_ping_interval_secs,
        )
        .await
        {
            Ok(scout_id) => {
                info!(agent_id = %agent.id, scout_id = %scout_id, "skill scout dispatched")
            }
            Err(e) => warn!(agent_id = %agent.id, error = %e, "skill scout spawn failed"),
        }
    }

    /// The concrete model string to store on the scout fork: per-agent
    /// `skill_scout_model` override → `config.skills.scout.default_model`, with a
    /// tier keyword resolved through the tier table here. A raw-alias override is
    /// honored (passed through for the dispatcher to resolve); a tier-keyword
    /// default is resolved now, because the dispatcher's `resolve_agent_model`
    /// does not understand tier keywords and would hand the bare keyword to genai.
    async fn resolve_scout_model(&self, agent: &Agent) -> Option<String> {
        let per_agent = match db::get_skill_scout_model(&self.pool, &agent.id).await {
            Ok(m) => m,
            Err(e) => {
                warn!(agent_id = %agent.id, error = %e, "skill scout: model read failed, using default");
                None
            }
        };
        Some(crate::skills::scout::resolve_scout_model_value(
            per_agent,
            &self.skills_config.scout.default_model,
            &self.resolved_tiers,
        ))
    }

    /// Flush any buffered stream + reasoning content and emit AgentStreamEnd.
    fn flush_and_end_stream(
        &self,
        agent_id: &str,
        chunk_buffer: &mut String,
        reasoning_buffer: &mut String,
    ) {
        if !chunk_buffer.is_empty() {
            events::emit(
                &self.events,
                SystemEvent::AgentStreamChunk {
                    agent_id: agent_id.to_string(),
                    content: std::mem::take(chunk_buffer),
                },
            );
        }
        if !reasoning_buffer.is_empty() {
            events::emit(
                &self.events,
                SystemEvent::AgentReasoningChunk {
                    agent_id: agent_id.to_string(),
                    content: std::mem::take(reasoning_buffer),
                },
            );
        }
        events::emit(
            &self.events,
            SystemEvent::AgentStreamEnd {
                agent_id: agent_id.to_string(),
            },
        );
    }
}

fn emit_history_entry(
    events: &broadcast::Sender<SystemEvent>,
    agent_id: &str,
    message: &ChatMessage,
    from_label: &str,
) {
    let mut entry = serde_json::to_value(message).unwrap_or_default();
    if let Some(obj) = entry.as_object_mut() {
        obj.insert(
            "created_at".to_string(),
            serde_json::json!(chrono::Utc::now().timestamp()),
        );
        obj.insert("from".to_string(), serde_json::json!(from_label));
    }
    events::emit(
        events,
        SystemEvent::AgentHistoryUpdated {
            agent_id: agent_id.to_string(),
            entry,
        },
    );
}

/// Returns `Some(new_id)` iff `id` contains a character outside Anthropic's
/// strict `tool_use.id` regex (`^[a-zA-Z0-9_-]+$`). The rewrite is a SHA-256
/// prefix so a matching `ToolCall.call_id` and `ToolResponse.call_id` collide
/// onto the same new id and stay paired.
fn sanitize_call_id(id: &str) -> Option<String> {
    use sha2::Digest;
    if !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let digest = sha2::Sha256::digest(id.as_bytes());
    Some(format!("id_{}", hex::encode(&digest[..16])))
}

/// Walk the history and rewrite cross-provider-incompatible tool_call ids in
/// place. Anthropic's API rejects ids outside `^[a-zA-Z0-9_-]+$`; other
/// providers (notably Moonshot/Kimi with `functions.<name>:<index>`) emit
/// shapes that fail this check. Pairs of `ContentPart::ToolCall` +
/// `ContentPart::ToolResponse` carrying the same raw id rewrite to the
/// same new id because `sanitize_call_id` is deterministic.
///
/// Returns the number of part-level rewrites (counted once per `ToolCall`
/// and once per `ToolResponse`).
fn sanitize_tool_call_ids_for_provider(
    messages: &mut [ChatMessage],
    target_is_anthropic: bool,
) -> usize {
    // No-op for non-Anthropic targets: only Anthropic rejects these shapes,
    // so rewriting (and logging) for any other provider is wasted work. The
    // rewrite exists solely for the swap-to-Anthropic case.
    if !target_is_anthropic {
        return 0;
    }
    let mut rewrites = 0usize;
    for msg in messages.iter_mut() {
        for part in msg.content.iter_mut() {
            match part {
                ContentPart::ToolCall(tc) => {
                    if let Some(new_id) = sanitize_call_id(&tc.call_id) {
                        tc.call_id = new_id;
                        rewrites += 1;
                    }
                }
                ContentPart::ToolResponse(tr) => {
                    if let Some(new_id) = sanitize_call_id(&tr.call_id) {
                        tr.call_id = new_id;
                        rewrites += 1;
                    }
                }
                _ => {}
            }
        }
    }
    rewrites
}

/// Scan message history for assistant messages with tool_calls not immediately
/// followed by a tool message with responses. For each orphan found, inject
/// synthetic error tool responses at the correct position.
///
/// Returns the number of repairs made.
fn repair_orphaned_tool_calls(messages: &mut Vec<ChatMessage>) -> usize {
    let mut repairs = 0;
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role != ChatRole::Assistant {
            i += 1;
            continue;
        }

        let tool_calls: Vec<ToolCall> = messages[i]
            .content
            .parts()
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolCall(tc) => Some(tc.clone()),
                _ => None,
            })
            .collect();

        if tool_calls.is_empty() {
            i += 1;
            continue;
        }

        let next_is_tool_response = messages
            .get(i + 1)
            .map(|m| {
                m.role == ChatRole::Tool
                    && m.content
                        .parts()
                        .iter()
                        .any(|p| matches!(p, ContentPart::ToolResponse(_)))
            })
            .unwrap_or(false);

        if !next_is_tool_response {
            let responses: Vec<ToolResponse> = tool_calls
                .iter()
                .map(|tc| {
                    ToolResponse::new(
                        tc.call_id.clone(),
                        serde_json::json!({
                            "error": format!(
                                "Tool '{}' did not complete — previous execution attempt failed. You may retry.",
                                tc.fn_name
                            )
                        })
                        .to_string(),
                    )
                })
                .collect();

            messages.insert(i + 1, build_tool_results_message(responses));
            repairs += 1;
            // Skip past the just-inserted message so forward iteration doesn't re-inspect it
            i += 1;
        }
        i += 1;
    }
    repairs
}

/// Substring-match list against the key name (case-insensitive). Any tool-arg
/// object key containing one of these has its value replaced with `[REDACTED]`
/// when formatted for `tracing::debug!`. Long but not-sensitive values still
/// fall through to the 80-char truncation path.
///
/// Covers the realistic credential-bearing key names across the agent tool
/// surface (HTTP integrations, MCP env_credentials, bash env injection, ask_user
/// credential collection, etc.). Substring match catches case variants like
/// `apiKey`, `BearerToken`, `OAuthSecret`.
const SENSITIVE_KEY_SUBSTRINGS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "secret",
    "bearer",
    "api_key",
    "apikey",
    "authorization",
    "credential",
];

fn key_is_sensitive(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_KEY_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Redact tool argument values for safe logging.
///
/// Two-tier protection:
/// 1. **Key-name redaction**: any object key whose name contains a sensitive
///    substring (`token`, `password`, `secret`, `bearer`, `api_key`,
///    `authorization`, `credential`, etc., case-insensitive) has its value
///    fully replaced with `[REDACTED]` — even a short literal token leaks
///    enough to identify the credential if it hits a log aggregator.
/// 2. **Length truncation**: non-sensitive values longer than 80 chars are
///    head-truncated with a `(N chars)` suffix so very-long inputs (huge
///    `bash.command`, big JSON payloads) don't bloat the debug log line.
///
/// Non-object args fall back to length truncation only — they're rare on
/// tool calls (most genai schemas declare object args) but the fallback
/// preserves the old behavior so log lines for stringly-typed tool args
/// keep their truncation.
fn redact_tool_args(args: &serde_json::Value) -> String {
    const MAX_VALUE_LEN: usize = 80;

    match args {
        serde_json::Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    if key_is_sensitive(k) {
                        return format!("{}: [REDACTED]", k);
                    }
                    let s = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if s.len() > MAX_VALUE_LEN {
                        let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                        format!("{}: \"{}...\"({} chars)", k, &s[..boundary], s.len())
                    } else {
                        format!("{}: {}", k, v)
                    }
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        other => {
            let s = other.to_string();
            if s.len() > MAX_VALUE_LEN {
                let boundary = s.floor_char_boundary(MAX_VALUE_LEN);
                format!("{}...({} chars)", &s[..boundary], s.len())
            } else {
                s
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mid-turn compaction cap is local to `run_tool_loop` (a single
    /// large function) and isn't exposed as a module-level const, so we
    /// pin its value via source grep — the comment above the const names
    /// the invariant ("after this many compactions trip the guard in a
    /// single turn, fall back to defensive abort"), and the value
    /// determines whether one compaction or two are permitted before the
    /// abort path fires. A regression that drops it back to 1 would
    /// re-introduce the off-by-one where the documented "two compactions
    /// is plenty" intent and the actual behavior diverged.
    #[test]
    fn mid_turn_compaction_cap_permits_two_compactions_before_abort() {
        let src = include_str!("mod.rs");
        assert!(
            src.contains("const MAX_MID_TURN_COMPACTIONS: u32 = 2;"),
            "MAX_MID_TURN_COMPACTIONS must remain 2 — the abort fires only \
             when `mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS`, so a \
             cap of 1 aborts after the FIRST compaction (off-by-one)."
        );
        // Defense-in-depth: pin the comparison shape too so a refactor
        // that changes `>=` to `>` doesn't silently turn the cap into "3
        // compactions permitted" without anyone noticing.
        assert!(
            src.contains("mid_turn_compactions >= MAX_MID_TURN_COMPACTIONS"),
            "abort condition must remain `>=` — `>` would let one extra \
             compaction slip past the cap each turn"
        );
    }

    #[test]
    fn tail_cache_breakpoint_marks_only_the_last_message() {
        let msgs = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("u1"),
            ChatMessage::assistant("a1"),
        ];
        let marked = with_tail_cache_breakpoint(msgs);
        // Exactly one cache_control marker, on the final message.
        let with_cc: Vec<usize> = marked
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.options
                    .as_ref()
                    .and_then(|o| o.cache_control.clone())
                    .is_some()
            })
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            with_cc,
            vec![2],
            "only the last message gets the breakpoint"
        );
        assert!(matches!(
            marked[2]
                .options
                .as_ref()
                .and_then(|o| o.cache_control.clone()),
            Some(CacheControl::Ephemeral)
        ));
    }

    #[test]
    fn tail_cache_breakpoint_handles_empty() {
        // No panic, no marker, on an empty message list.
        assert!(with_tail_cache_breakpoint(Vec::new()).is_empty());
    }

    #[test]
    fn cap_tool_response_passes_short_content_through_untouched() {
        let small = serde_json::json!({"results": ["a", "b", "c"]}).to_string();
        let out = cap_tool_response(small.clone(), "web_search");
        assert_eq!(out, small);
    }

    fn send_msg_args(to: &str) -> serde_json::Value {
        serde_json::json!({ "to_agent": to, "payload": "hi" })
    }

    #[test]
    fn dup_cap_allows_calls_under_limit() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_blocks_fourth_call_to_same_target() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &args, 3);
        }
        let err = check_send_message_dup_cap(&mut c, "send_message", &args, 3)
            .expect("fourth call must be blocked");
        assert!(err.contains("alice"), "error must name the target: {err}");
        assert!(err.contains("cap: 3"), "error must name the cap: {err}");
        assert!(
            err.contains("End your turn"),
            "error must give corrective action: {err}"
        );
        // Counter must NOT increment past the cap.
        assert_eq!(c.get("send_message:alice").copied(), Some(3));
    }

    #[test]
    fn dup_cap_per_target() {
        let mut c = HashMap::new();
        let alice = send_msg_args("alice");
        let bob = send_msg_args("bob");
        for _ in 0..3 {
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3);
        }
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &alice, 3).is_some(),
            "alice should be capped"
        );
        assert!(
            check_send_message_dup_cap(&mut c, "send_message", &bob, 3).is_none(),
            "bob has its own counter and should pass"
        );
    }

    #[test]
    fn dup_cap_only_applies_to_send_message() {
        let mut c = HashMap::new();
        let args = send_msg_args("alice");
        for _ in 0..50 {
            assert!(
                check_send_message_dup_cap(&mut c, "ask_agent", &args, 3).is_none(),
                "ask_agent is not capped"
            );
            assert!(
                check_send_message_dup_cap(&mut c, "spawn_agent", &args, 3).is_none(),
                "spawn_agent is not capped"
            );
        }
    }

    #[test]
    fn dup_cap_missing_to_agent_returns_none() {
        // send_message used to respond to a callback derives the recipient
        // via db lookup, not the `to_agent` arg — those calls must bypass.
        let mut c = HashMap::new();
        let args = serde_json::json!({ "callback_id": "cb-1", "payload": "ok" });
        for _ in 0..10 {
            assert!(check_send_message_dup_cap(&mut c, "send_message", &args, 3).is_none());
        }
        assert!(c.is_empty(), "no counter entry when to_agent is absent");
    }

    /// Source-level regression guard for the duplicate-tool-name death
    /// loop observed 2026-05-04. When two integrations attached to the
    /// same agent produced the same tool name (e.g. two catalog installs
    /// of the telegram slug under different `name_prefix` values), both
    /// landed in `tools_def` and the LLM client returned 400 "function
    /// name X is duplicated" every turn — agent stuck forever. The
    /// `validate_http_integration_tool_name` gate is the primary
    /// prevention; `build_tool_artifacts` carries a `HashSet`-based
    /// dedup as defense in depth so a duplicate that slipped in via any
    /// other path (DB-level edit, future attach-existing flow,
    /// concurrent install pre-validation race) doesn't take an agent
    /// permanently dark. Lock the pattern in source so a future refactor
    /// can't silently revert it.
    #[test]
    fn build_tool_artifacts_dedupes_tool_names() {
        let src = include_str!("mod.rs");
        let fn_start = src
            .find("async fn build_tool_artifacts(")
            .expect("build_tool_artifacts must exist");
        let window_end = (fn_start + 4096).min(src.len());
        let window = &src[fn_start..window_end];

        // Defense-in-depth dedup must use a set keyed on tool name and
        // skip duplicates. We don't pin the exact identifier, but the
        // load-bearing pieces must be present:
        assert!(
            window.contains("seen_tool_names"),
            "build_tool_artifacts must track tool names already seen so duplicate \
             integrations don't poison the LLM call (cf. duplicate-tool-name 400 \
             loop, 2026-05-04). Expected `seen_tool_names` HashSet missing."
        );
        assert!(
            window.contains("HashSet"),
            "build_tool_artifacts must use HashSet for the dedup tracker"
        );
        assert!(
            window.contains(".insert("),
            "build_tool_artifacts must use HashSet::insert's bool return to \
             detect duplicates (false on collision)"
        );
        // The duplicate path must `continue` (skip the push) — without
        // this the integration is still added even though it's flagged.
        assert!(
            window.contains("continue;"),
            "build_tool_artifacts must skip duplicates with `continue;` after \
             the warn log; otherwise the dedup is decorative"
        );
        // And it must log so operators can diagnose without grepping
        // every turn's output.
        assert!(
            window.contains("warn!"),
            "build_tool_artifacts must `warn!` on duplicates so operators can \
             see which integration was dropped and clean up the colliding pair"
        );
    }

    #[test]
    fn cap_tool_response_truncates_oversize_content_into_envelope() {
        let big = "x".repeat(MAX_TOOL_RESPONSE_CHARS + 10_000);
        let original_len = big.len();
        let out = cap_tool_response(big, "web_search");
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("envelope must be valid JSON");
        assert_eq!(parsed["truncated"], serde_json::json!(true));
        assert_eq!(
            parsed["original_len"].as_u64().unwrap() as usize,
            original_len
        );
        assert_eq!(parsed["tool_name"], serde_json::json!("web_search"));
        let head = parsed["head"].as_str().unwrap();
        assert_eq!(head.len(), MAX_TOOL_RESPONSE_CHARS);
        assert!(parsed["note"].as_str().unwrap().contains("truncated"));
    }

    #[test]
    fn cap_tool_response_keeps_envelope_size_dominated_by_head() {
        let big = "y".repeat(MAX_TOOL_RESPONSE_CHARS * 2);
        let out = cap_tool_response(big, "mcp_telegram_send_message");
        // Envelope (truncated/original_len/tool_name/note) is bounded; the
        // capped output should be MAX + a small overhead, never close to 2×.
        assert!(out.len() < MAX_TOOL_RESPONSE_CHARS + 1_000);
    }

    #[test]
    fn count_tools_def_tokens_scales_with_number_of_tools() {
        let one = vec![genai::chat::Tool::new("t1")
            .with_description("does the thing")
            .with_schema(serde_json::json!({"type": "object"}))];
        let many: Vec<_> = (0..10)
            .map(|i| {
                genai::chat::Tool::new(format!("t{}", i))
                    .with_description("does the thing")
                    .with_schema(serde_json::json!({"type": "object"}))
            })
            .collect();
        let one_tokens = context::count_tools_def_tokens(&one);
        let many_tokens = context::count_tools_def_tokens(&many);
        assert!(
            one_tokens > 0,
            "single tool should contribute non-zero tokens"
        );
        // Not exactly 10× because of name digit length, but clearly larger.
        assert!(
            many_tokens > one_tokens * 5,
            "many_tokens={} should be substantially larger than one_tokens={}",
            many_tokens,
            one_tokens,
        );
    }

    #[test]
    fn interrupted_tool_result_payload_carries_cause_and_interrupted_flag() {
        // Wire-shape regression. The next-turn LLM sees these as structured
        // tool failures; the visualizer surfaces them as "interrupted" rows.
        // Both shapes must remain stable.
        let s =
            interrupted_tool_result_payload("bash", crate::interrupt::InterruptCause::OperatorStop)
                .expect("OperatorStop must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["interrupted"], true);
        assert_eq!(v["cause"], "operator_stop");
        assert!(
            v["error"].as_str().unwrap().contains("bash"),
            "error string should name the tool, got: {}",
            v["error"]
        );
        assert!(
            v["error"].as_str().unwrap().contains("operator_stop"),
            "error string should name the cause"
        );

        let p = interrupted_tool_result_payload(
            "http_get",
            crate::interrupt::InterruptCause::PriorityMessage,
        )
        .expect("PriorityMessage must yield a synthetic payload");
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["cause"], "priority_message");
    }

    #[test]
    fn interrupted_tool_result_payload_is_none_for_terminated() {
        // Terminations are a clean cut — no synthetic tool_result is written
        // for in-flight or un-started tool calls in the round. There's no
        // next prompt that needs balanced tool_use ↔ tool_result, and a
        // synthetic `"interrupted by terminated"` entry would surface as a
        // misleading tool error in the agent's final history (this is the
        // regression: an ephemeral agent's auto-terminate would otherwise
        // leak the synthetic into the chat panel — see screenshot from the
        // user report).
        assert!(interrupted_tool_result_payload(
            "send_message",
            crate::interrupt::InterruptCause::Terminated,
        )
        .is_none());
    }

    // ---- redact_tool_args ----

    #[test]
    fn redact_tool_args_replaces_sensitive_key_values_with_redacted_marker() {
        // Each canonical sensitive-key variant maps to [REDACTED] regardless
        // of value length. Locks the SENSITIVE_KEY_SUBSTRINGS list.
        for key in [
            "token",
            "password",
            "passwd",
            "secret",
            "bearer",
            "api_key",
            "apikey",
            "authorization",
            "credential",
        ] {
            let args = serde_json::json!({ key: "sk-actually-a-real-looking-token" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("sk-actually-a-real-looking-token"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_case_insensitive_substring_match_on_key() {
        // Catches case variants and substring keys: `apiKey`, `BearerToken`,
        // `OAuthSecret`, `clientCredential`, `pAsSwOrD`.
        for key in [
            "apiKey",
            "BearerToken",
            "OAuthSecret",
            "clientCredential",
            "pAsSwOrD",
            "MY_API_KEY",
            "authToken",
        ] {
            let args = serde_json::json!({ key: "leaky-value-xyz" });
            let out = redact_tool_args(&args);
            assert!(
                out.contains("[REDACTED]"),
                "{} should redact; got: {}",
                key,
                out
            );
            assert!(
                !out.contains("leaky-value-xyz"),
                "{} must NOT leak value; got: {}",
                key,
                out
            );
        }
    }

    #[test]
    fn redact_tool_args_truncates_non_sensitive_long_values_with_char_count() {
        // Long `payload` (non-sensitive key) gets truncated, not redacted.
        let long_val = "x".repeat(200);
        let args = serde_json::json!({ "payload": long_val.clone() });
        let out = redact_tool_args(&args);
        assert!(out.contains("payload:"));
        assert!(
            out.contains("(200 chars)"),
            "should include char count; got: {}",
            out
        );
        assert!(
            out.contains("..."),
            "should include truncation marker; got: {}",
            out
        );
        // Truncated head must be short — 80 chars + format overhead, not the full 200.
        assert!(
            out.len() < long_val.len(),
            "output should be shorter than input"
        );
    }

    #[test]
    fn redact_tool_args_passes_short_non_sensitive_values_through() {
        let args = serde_json::json!({ "to_agent": "alice", "msg_type": "standard" });
        let out = redact_tool_args(&args);
        // Both values present, not redacted, not truncated.
        assert!(out.contains("alice"), "got: {}", out);
        assert!(out.contains("standard"), "got: {}", out);
        assert!(!out.contains("[REDACTED]"));
    }

    #[test]
    fn redact_tool_args_handles_non_object_args() {
        // Array / scalar — fall back to length-only truncation.
        let arr = serde_json::json!(["a", "b", "c"]);
        let out = redact_tool_args(&arr);
        assert!(out.contains("a"));

        let scalar = serde_json::json!(42);
        assert_eq!(redact_tool_args(&scalar), "42");
    }

    #[test]
    fn redact_tool_args_multiple_sensitive_keys_all_redacted_independently() {
        let args = serde_json::json!({
            "url": "https://api.example.com/v1",
            "bearer": "sk-abc-123",
            "api_key": "key-xyz-456",
            "method": "POST",
        });
        let out = redact_tool_args(&args);
        // Sensitive keys both redacted.
        assert!(out.contains("bearer: [REDACTED]"), "got: {}", out);
        assert!(out.contains("api_key: [REDACTED]"), "got: {}", out);
        // Non-sensitive keys pass through with values.
        assert!(out.contains("https://api.example.com/v1"));
        assert!(out.contains("POST"));
        // No plaintext credentials leak.
        assert!(!out.contains("sk-abc-123"));
        assert!(!out.contains("key-xyz-456"));
    }

    // -----------------------------------------------------------------
    // Cross-provider tool_call id sanitization
    // -----------------------------------------------------------------

    #[test]
    fn sanitize_call_id_passes_anthropic_compatible_ids_through() {
        assert_eq!(sanitize_call_id("toolu_01ABCxyz"), None);
        assert_eq!(sanitize_call_id("call_abc_123-def"), None);
        assert_eq!(sanitize_call_id("simple"), None);
    }

    #[test]
    fn sanitize_call_id_rewrites_moonshot_shape() {
        // `functions.<name>:<index>` is the documented Moonshot/Kimi shape.
        // Anthropic's regex (`^[a-zA-Z0-9_-]+$`) rejects both `.` and `:`.
        let out =
            sanitize_call_id("functions.search:0").expect("moonshot-shape id must be rewritten");
        assert!(out.starts_with("id_"), "got: {out}");
        // Match the Anthropic regex character set.
        assert!(
            out.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "rewrite must satisfy Anthropic's regex; got: {out}"
        );
    }

    #[test]
    fn sanitize_call_id_is_deterministic() {
        // Locks the load-bearing property: a `ToolCall` and its matching
        // `ToolResponse` (carrying the same raw id) must rewrite to the
        // same new id so the pair stays balanced.
        let a = sanitize_call_id("functions.search:0").unwrap();
        let b = sanitize_call_id("functions.search:0").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn sanitize_call_id_rewrites_empty_string() {
        // Empty id is also outside the regex (which requires `+`, not `*`).
        // Defensive: rewrite rather than pass through.
        assert!(sanitize_call_id("").is_some());
    }

    #[test]
    fn sanitize_tool_call_ids_balances_call_and_response_pair() {
        // The exact scenario from the visualizer-reported bug: a stored
        // assistant message with a Moonshot-shape ToolCall, followed by a
        // tool message with the matching ToolResponse. After sanitization,
        // both ids must equal each other (or Anthropic rejects the next
        // turn for unmatched tool_use ↔ tool_result blocks).
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                raw_id.to_string(),
                serde_json::json!({"stdout": "file.txt"}).to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, true);
        assert_eq!(rewrites, 2, "one ToolCall + one ToolResponse rewritten");

        let new_call_id = match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => tc.call_id.clone(),
            _ => panic!("expected ToolCall"),
        };
        let new_response_id = match &messages[1].content.parts()[0] {
            ContentPart::ToolResponse(tr) => tr.call_id.clone(),
            _ => panic!("expected ToolResponse"),
        };
        assert_eq!(
            new_call_id, new_response_id,
            "ToolCall.call_id and ToolResponse.call_id must rewrite to the same value to stay paired",
        );
        assert!(new_call_id.starts_with("id_"));
        assert_ne!(new_call_id, raw_id);
    }

    #[test]
    fn sanitize_tool_call_ids_skips_non_anthropic_target() {
        // The gate: a Kimi-shaped id must be left untouched (and no rewrite
        // counted, so no log fires) when the turn's target provider isn't
        // Anthropic — Kimi accepts its own id shapes.
        let raw_id = "functions.bash:0";
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: raw_id.to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({"command": "ls"}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let mut messages = vec![assistant];
        let rewrites = sanitize_tool_call_ids_for_provider(&mut messages, false);
        assert_eq!(rewrites, 0, "non-Anthropic target must not rewrite");
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => {
                assert_eq!(
                    tc.call_id, raw_id,
                    "id left untouched for a non-Anthropic target"
                )
            }
            _ => panic!("expected ToolCall"),
        }
    }

    #[test]
    fn sanitize_tool_call_ids_is_noop_on_clean_history() {
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: MessageContent::from_tool_calls(vec![ToolCall {
                call_id: "toolu_01ABCxyz".to_string(),
                fn_name: "bash".to_string(),
                fn_arguments: serde_json::json!({}),
                thought_signatures: None,
            }]),
            options: None,
        };
        let tool = ChatMessage {
            role: ChatRole::Tool,
            content: MessageContent::from_tool_responses(vec![ToolResponse::new(
                "toolu_01ABCxyz".to_string(),
                "{}".to_string(),
            )]),
            options: None,
        };
        let mut messages = vec![assistant, tool];
        assert_eq!(sanitize_tool_call_ids_for_provider(&mut messages, true), 0);
        // Ids unchanged.
        match &messages[0].content.parts()[0] {
            ContentPart::ToolCall(tc) => assert_eq!(tc.call_id, "toolu_01ABCxyz"),
            _ => panic!("expected ToolCall"),
        };
    }
}

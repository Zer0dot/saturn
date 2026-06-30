//! Shared skill-fork spawning, used by both the agent-side `use_skill` tool
//! and the user-side `POST /agents/:id/use_skill` endpoint. Centralizes the
//! delicate create-fork → seed-procedure → create-callback → pin → queue-
//! trigger → emit sequence so the two callers can't drift.
//!
//! The fork machinery is identical to `ask_agent`'s; only the seed differs
//! (a rendered skill procedure instead of inherited Q&A context). The caller
//! supplies the `asker` (Agent for the tool, User for the REST endpoint),
//! which determines how the eventual result is delivered: an Agent asker gets
//! a CallbackResponse in its inbox; a User asker gets `response_payload` +
//! a `UserCallbackFulfilled` SSE (handled in `send_message`'s fulfill path).

use crate::db::{self, Agent, Callback, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::skills::invoke;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use tokio::sync::broadcast;

/// Everything `spawn_skill_fork` needs. Borrowed where possible so callers
/// don't allocate just to pass through.
pub struct SkillForkParams<'a> {
    pub skill_name: &'a str,
    /// SKILL.md body with `$`-substitutions already applied.
    pub rendered_body: &'a str,
    pub allowed_tools: &'a [String],
    /// Who asked — drives result delivery (Agent inbox vs user callback path).
    pub asker: MessageSender,
    /// Display id for SSE `caller_id` / `CallbackCreated.from`. The asker's id
    /// (agent id or user id).
    pub caller_label: String,
    /// The fork's `ephemeral_parent_id` — its lineage host. For the agent tool
    /// this is the calling agent; for user invocation it's the chosen host.
    pub parent_agent_id: &'a str,
    /// `None` → isolated (no inherited history). `Some(rowid)` → contextual
    /// (fork inherits the host's history up to this rowid).
    pub snapshot: Option<i64>,
    pub model: Option<&'a str>,
    pub workstream: Option<&'a str>,
    pub callback_ping_interval: u64,
    /// Skills storage root (`config.skills.dir`) — source for staging the
    /// skill's supporting files into the fork workspace.
    pub skills_dir: &'a str,
    /// Workspace root (`config.workspace.root`) when isolation is enabled;
    /// `None` disables file staging (multi-file skills degrade to body-only).
    pub workspace_root: Option<&'a str>,
    /// User to chown staged files to, so the fork's bash user can read them.
    pub bash_user: Option<&'a str>,
}

/// Failure modes the caller must distinguish: `Create` means no fork exists
/// (nothing to clean up); `Setup` means the fork was created but a later step
/// failed — the caller MUST terminate `fork_id` to avoid an immortal orphan
/// with partial state (it has `idle_timeout_secs = 0`).
pub enum SkillForkError {
    Create(String),
    Setup { fork_id: String, msg: String },
}

impl SkillForkError {
    pub fn message(&self) -> &str {
        match self {
            SkillForkError::Create(m) => m,
            SkillForkError::Setup { msg, .. } => msg,
        }
    }
}

/// Create + seed + wire a skill-execution fork. Emits the standard four SSE
/// events (`AgentSpawned`, `CallbackCreated`, `MessageSent`, `SkillInvoked`)
/// on success. Returns the fork and its spawn callback; the result of the
/// skill arrives later via that callback.
pub async fn spawn_skill_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    p: SkillForkParams<'_>,
) -> Result<(Agent, Callback), SkillForkError> {
    // Fork title is the skill name (stable across invocations → prompt-cache
    // friendly). No persona addendum (system_prompt=None) — the skill runs
    // clean, not as the host's persona.
    let fork = db::create_ephemeral_agent(
        pool,
        &format!("{} (skill)", p.skill_name),
        None,
        Some(p.parent_agent_id),
        None,
        p.model,
        // Skill forks run clean (own model, not the host's persona) → use the
        // global default reasoning effort rather than inheriting the host's.
        None,
        p.workstream,
        p.parent_agent_id,
        p.snapshot,
    )
    .await
    .map_err(|e| SkillForkError::Create(format!("Failed to create skill fork: {}", e)))?;

    // Stage the skill's supporting files into the fork's workspace under
    // `./skill/` so the fork can read them on demand (progressive disclosure —
    // nothing auto-loaded into context). Best-effort: a failure logs and the
    // seed tells the fork the files are unavailable rather than aborting the
    // whole invocation. `file_count` drives the seed note even when staging is
    // skipped (workspace disabled), so the fork knows the files exist.
    let file_count =
        super::storage::list_supporting_files(std::path::Path::new(p.skills_dir), p.skill_name)
            .map(|v| v.len())
            .unwrap_or(0);
    let staged = if file_count > 0 {
        match p.workspace_root {
            Some(root) => {
                stage_supporting_files(p.skills_dir, p.skill_name, &fork.id, root, p.bash_user)
            }
            None => false,
        }
    } else {
        false
    };
    let files_note = invoke::supporting_files_note(file_count, staged);

    let setup = async {
        // Seed the procedure as a `from_label='system'` row. With an isolated
        // fork this is the only history; with a contextual fork it sorts after
        // the inherited host rows.
        let seed = invoke::build_fork_seed(
            p.skill_name,
            p.rendered_body,
            p.allowed_tools,
            files_note.as_deref(),
        );
        let marker = ChatMessage {
            role: ChatRole::System,
            content: MessageContent::from_text(seed),
            options: None,
        };
        db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
            .await
            .map_err(|e| format!("Failed to seed skill procedure: {}", e))?;

        let callback = db::create_callback(
            pool,
            &p.asker,
            Some(&fork.id),
            p.callback_ping_interval,
            None,
            Some(&format!("skill:{}", p.skill_name)),
            None,
            None,
            None,
            None,
        )
        .await
        .map_err(|e| format!("Failed to create callback: {}", e))?;

        db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
            .await
            .map_err(|e| format!("Failed to pin spawn callback: {}", e))?;

        // The CallbackRequest framing (message_builder) already tells the fork
        // to respond via send_message with this callback_id; the trigger text
        // just kicks off execution.
        let trigger = format!(
            "Execute the skill `{}` per the procedure in your context. Return your final result \
             by calling send_message with the callback_id below.",
            p.skill_name
        );
        let msg = db::create_message(
            pool,
            &p.asker,
            &fork.id,
            MessageType::CallbackRequest,
            p.workstream,
            &trigger,
            Some(&callback.id),
            None,
        )
        .await
        .map_err(|e| format!("Failed to enqueue skill trigger: {}", e))?;

        Ok::<_, String>((callback, msg))
    }
    .await;

    let (callback, msg) = match setup {
        Ok(t) => t,
        Err(msg) => {
            return Err(SkillForkError::Setup {
                fork_id: fork.id.clone(),
                msg,
            })
        }
    };

    events::emit(
        events,
        SystemEvent::AgentSpawned {
            id: fork.id.clone(),
            parent_id: fork.parent_id.clone(),
            title: fork.title.clone(),
            role: fork.role.clone(),
            ephemeral_parent_id: fork.ephemeral_parent_id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::CallbackCreated {
            id: callback.id.clone(),
            from: p.caller_label.clone(),
            to: fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender: p.asker.clone(),
            to: fork.id.clone(),
            workstream: p.workstream.map(|s| s.to_string()),
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            payload: msg.payload.clone(),
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    events::emit(
        events,
        SystemEvent::SkillInvoked {
            caller_id: p.caller_label,
            skill_name: p.skill_name.to_string(),
            ephemeral: true,
            fork_id: Some(fork.id.clone()),
        },
    );

    Ok((fork, callback))
}

/// Copy a skill's supporting files from `{skills_dir}/{skill_name}/` into the
/// fork's workspace under `{workspace_root}/agents/{fork_id}/skill/`, preserving
/// relative subpaths, then chown the fork's dir tree to `bash_user` so the
/// fork's bash user can read them. Returns `true` iff at least one file landed.
///
/// Best-effort: per-file failures are logged and skipped; the caller treats a
/// `false` return as "files unavailable" in the seed note. We chown the fork's
/// whole base dir (not just `skill/`) because pre-creating the subtree here
/// means the dispatcher's later `ensure_agent_owned_dir` sees the dir already
/// exists and skips its own chown.
fn stage_supporting_files(
    skills_dir: &str,
    skill_name: &str,
    fork_id: &str,
    workspace_root: &str,
    bash_user: Option<&str>,
) -> bool {
    use std::path::Path;
    let root = Path::new(skills_dir);
    let files = match super::storage::list_supporting_files(root, skill_name) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(skill = %skill_name, error = %e, "skill file staging: list failed");
            return false;
        }
    };
    if files.is_empty() {
        return false;
    }
    let base = Path::new(workspace_root).join("agents").join(fork_id);
    let skill_dst = base.join("skill");
    let mut any = false;
    for (rel, _size) in &files {
        let content = match super::storage::read_supporting_file(root, skill_name, rel) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(skill = %skill_name, file = %rel, error = %e, "skill file staging: read failed");
                continue;
            }
        };
        let dst = skill_dst.join(rel);
        if let Some(parent) = dst.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(skill = %skill_name, file = %rel, error = %e, "skill file staging: mkdir failed");
                continue;
            }
        }
        if let Err(e) = std::fs::write(&dst, &content) {
            tracing::warn!(skill = %skill_name, file = %rel, error = %e, "skill file staging: write failed");
            continue;
        }
        any = true;
    }
    if any {
        if let Err(e) = crate::workspace::ensure_agent_owned_dir(&base, bash_user) {
            tracing::warn!(fork_id = %fork_id, error = %e, "skill file staging: chown failed");
        }
    }
    any
}

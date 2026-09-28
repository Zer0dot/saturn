//! Shared skill-fork spawning for `use_skill` (agent tool) and
//! `POST /agents/:id/use_skill` — centralizes create→seed→callback→pin→trigger→emit.
//!
//! Mirrors `ask_agent`'s fork machinery (seed is a rendered procedure, not
//! inherited Q&A). Delivery depends on `asker`: Agent gets a CallbackResponse
//! in its inbox; User gets `response_payload` + a `UserCallbackFulfilled` SSE.

use crate::db::{self, Agent, Callback, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::skills::invoke;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use tokio::sync::broadcast;

/// Everything `spawn_skill_fork` needs (borrowed to avoid pass-through allocs).
pub struct SkillForkParams<'a> {
    pub skill_name: &'a str,
    /// SKILL.md body with `$`-substitutions already applied.
    pub rendered_body: &'a str,
    pub allowed_tools: &'a [String],
    /// Who asked — drives result delivery (Agent inbox vs user callback path).
    pub asker: MessageSender,
    /// Display id for SSE `caller_id`/`CallbackCreated.from` — the asker's id.
    pub caller_label: String,
    /// `ephemeral_parent_id`: lineage host — calling agent, or the user's chosen host.
    pub parent_agent_id: &'a str,
    /// `None` = isolated (no history); `Some(rowid)` = inherits host history up to rowid.
    pub snapshot: Option<i64>,
    pub model: Option<&'a str>,
    pub workstream: Option<&'a str>,
    pub callback_ping_interval: u64,
    /// Skills storage root (`config.skills.dir`) — source for staging supporting files.
    pub skills_dir: &'a str,
    /// Workspace root when isolation is on; `None` disables staging (body-only fallback).
    pub workspace_root: Option<&'a str>,
    /// User to chown staged files to, so the fork's bash user can read them.
    pub bash_user: Option<&'a str>,
}

/// `Create`: no fork exists, nothing to clean up. `Setup`: fork exists but a later
/// step failed — caller MUST terminate `fork_id` (else immortal orphan, idle_timeout=0).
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

/// Creates + seeds + wires a skill-execution fork; emits AgentSpawned/CallbackCreated/
/// MessageSent/SkillInvoked. Returns the fork + spawn callback; the result arrives via it.
pub async fn spawn_skill_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    p: SkillForkParams<'_>,
) -> Result<(Agent, Callback), SkillForkError> {
    // Fork title = skill name (prompt-cache friendly); no persona addendum — runs clean.
    let fork = db::create_ephemeral_agent(
        pool,
        &format!("{} (skill)", p.skill_name),
        None,
        Some(p.parent_agent_id),
        None,
        p.model,
        // Skill forks run clean → use the global default reasoning effort, not the host's.
        None,
        p.workstream,
        p.parent_agent_id,
        p.snapshot,
    )
    .await
    .map_err(|e| SkillForkError::Create(format!("Failed to create skill fork: {}", e)))?;

    // Stages supporting files into `./skill/` for on-demand read (progressive disclosure,
    // nothing auto-loaded); best-effort — failures log, note says "unavailable", no abort.
    let file_count =
        super::storage::list_supporting_files(std::path::Path::new(p.skills_dir), p.skill_name)
            .map(|v| v.len())
            .unwrap_or(0);
    let staged = if file_count > 0 {
        match p.workspace_root {
            Some(root) => {
                let _guard = crate::workspace::lock_agent_workspace(&fork.id).await;
                let live = matches!(db::get_agent(pool, &fork.id).await,
                    Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated);
                live && stage_supporting_files(
                    p.skills_dir,
                    p.skill_name,
                    &fork.id,
                    root,
                    p.bash_user,
                )
            }
            None => false,
        }
    } else {
        false
    };
    let files_note = invoke::supporting_files_note(file_count, staged);

    let setup = async {
        // Seeds procedure as a `from_label='system'` row, sorted after inherited history.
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

        let trigger = format!(
            "Execute the skill `{}` per the procedure in your context, then close with your \
             final result — that reply is what the caller receives.",
            p.skill_name
        );
        let msg = db::create_message(
            pool,
            &p.asker,
            &fork.id,
            MessageType::CallbackRequest,
            db::Urgency::Normal,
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
            avatar_path: None,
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
            urgency: "normal".to_string(),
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

    // Usage signal (both fork paths — agent tool + REST): host attachment row
    // (if any) + canvas-wide last_used_at. Best-effort.
    let now = chrono::Utc::now().timestamp();
    if let Err(e) = db::bump_skill_usage(pool, p.parent_agent_id, p.skill_name, now).await {
        tracing::warn!(skill = %p.skill_name, error = %e, "skill usage bump failed");
    }

    Ok((fork, callback))
}

/// Copies a skill's supporting files from `{skills_dir}/{skill_name}/` into
/// `{workspace_root}/agents/{fork_id}/skill/` (preserving subpaths), then chowns the tree.
///
/// Best-effort: per-file failures log/skip (`false` = "unavailable" in the seed note).
/// Chowns the whole base dir so `ensure_agent_owned_dir` later sees it already exists.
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

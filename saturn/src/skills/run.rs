//! Shared skill-fork spawning for `use_skill` (agent tool) and
//! `POST /agents/:id/use_skill` — centralizes create→seed→callback→pin→trigger→emit.
//!
//! Mirrors `ask_agent`'s fork machinery (seed is a rendered procedure, not
//! inherited Q&A). Delivery depends on `asker`: Agent gets a CallbackResponse
//! in its inbox; User gets `response_payload` + a `UserCallbackFulfilled` SSE.

use crate::db::{self, Agent, Callback, MessageSender, MessageType, SqlitePool};
use crate::events::{self, EventBus, SystemEvent};
use crate::fork_guidance;
use crate::skills::invoke;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use std::path::Path;

/// Everything `spawn_skill_fork` needs (borrowed to avoid pass-through allocs).
pub struct SkillForkParams<'a> {
    pub skill_name: &'a str,
    /// SKILL.md body with `$`-substitutions already applied.
    pub rendered_body: &'a str,
    pub allowed_tools: &'a [String],
    /// Who asked — drives result delivery (Agent inbox vs user callback path).
    pub asker: MessageSender,
    /// Display id for SSE `SkillInvoked.caller_id` — the asker's id.
    pub caller_label: String,
    /// `ephemeral_parent_id`: lineage host — calling agent, or the user's chosen host.
    pub parent_agent_id: &'a str,
    /// `None` = isolated (no history); `Some(rowid)` = inherits host history up to rowid.
    pub snapshot: Option<i64>,
    pub model: Option<&'a str>,
    pub model_tier: Option<&'a str>,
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
    events: &EventBus,
    p: SkillForkParams<'_>,
) -> Result<(Agent, Callback), SkillForkError> {
    let create = |error| SkillForkError::Create(format!("Failed to create skill fork: {error}"));
    let host = match p.snapshot {
        Some(_) => db::get_agent(pool, p.parent_agent_id)
            .await
            .map_err(create)?,
        None => None,
    };
    // Only a child of its host gets a prompt of its own.
    let (parent_id, instructions) = match &host {
        Some(host) => (host.parent_id.as_deref(), host.system_prompt.as_deref()),
        None => (Some(p.parent_agent_id), None),
    };
    let title = format!("{} (skill)", p.skill_name);
    let fork = db::create_ephemeral_agent_with_model_tier(
        pool,
        &title,
        None,
        parent_id,
        instructions,
        p.model,
        p.model_tier,
        // The global default effort, not the host's.
        None,
        p.workstream,
        p.parent_agent_id,
        p.snapshot,
    )
    .await
    .map_err(create)?;

    // Supporting files are staged into `./skill/` for on-demand reads;
    // best-effort, so a failure only changes the seed's note.
    let files = super::storage::list_supporting_files(Path::new(p.skills_dir), p.skill_name)
        .unwrap_or_default();
    let staged = match p.workspace_root {
        Some(root) if !files.is_empty() => {
            let _guard = crate::workspace::lock_agent_workspace(&fork.id).await;
            let live = matches!(db::get_agent(pool, &fork.id).await,
                Ok(Some(agent)) if agent.status != db::AgentStatus::Terminated);
            live && stage_supporting_files(&files, &p, &fork.id, root)
        }
        _ => false,
    };
    let files_note = invoke::supporting_files_note(files.len(), staged);

    let setup = async {
        // Seeds procedure as a `from_label='system'` row, sorted after inherited history.
        let mut seed = invoke::build_fork_seed(
            p.skill_name,
            p.rendered_body,
            p.allowed_tools,
            files_note.as_deref(),
        );
        if let Some(host) = &host {
            seed = fork_guidance::skill_seed(&seed, &title, &host.title);
        }
        let marker = ChatMessage {
            role: ChatRole::System,
            content: MessageContent::from_text(seed),
            options: None,
        };
        db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
            .await
            .map_err(|e| format!("Failed to seed skill procedure: {}", e))?;

        let callback = db::create_skill_callback(
            pool,
            &p.asker,
            &fork.id,
            p.callback_ping_interval,
            p.skill_name,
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
            db::NewMessage {
                msg_type: MessageType::CallbackRequest,
                workstream: p.workstream,
                callback_id: Some(&callback.id),
                ..db::NewMessage::new(&p.asker, &fork.id, &trigger)
            },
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

    events::emit(events, SystemEvent::agent_spawned(&fork));
    events::emit(events, SystemEvent::callback_created(&callback));
    events::emit_message_sent(events, &msg);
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

/// Copies `files` from `{skills_dir}/{skill}/` into
/// `{workspace_root}/agents/{fork_id}/skill/`, keeping subpaths. Creates the
/// trusted leaf first and writes agent-visible bytes only in the worker view.
/// Per-file failures are skipped; `false` means nothing was staged.
fn stage_supporting_files(
    files: &[(String, u64)],
    p: &SkillForkParams<'_>,
    fork_id: &str,
    workspace_root: &str,
) -> bool {
    let base = Path::new(workspace_root).join("agents").join(fork_id);
    if let Err(error) = crate::workspace::ensure_agent_owned_dir(&base, p.bash_user) {
        tracing::warn!(fork_id = %fork_id, %error, "skill staging workspace unavailable");
        return false;
    }
    let root = Path::new(p.skills_dir);
    let contents: Vec<_> = files
        .iter()
        .filter_map(|(rel, _)| {
            let bytes = super::storage::read_supporting_file(root, p.skill_name, rel).ok()?;
            Some((base.join("skill").join(rel), bytes))
        })
        .collect();
    crate::tools::agent_fs::with_agent_fs_blocking(p.bash_user, || {
        let mut any = false;
        for (dst, content) in contents {
            let parent_ready = dst
                .parent()
                .is_none_or(|parent| std::fs::create_dir_all(parent).is_ok());
            any |= parent_ready && std::fs::write(&dst, &content).is_ok();
        }
        any
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    fn params<'a>(host: &'a Agent, asker: MessageSender, label: &str) -> SkillForkParams<'a> {
        SkillForkParams {
            skill_name: "notes",
            rendered_body: "Write notes.",
            allowed_tools: &[],
            asker,
            caller_label: label.into(),
            parent_agent_id: &host.id,
            snapshot: None,
            model: None,
            model_tier: None,
            workstream: None,
            callback_ping_interval: 0,
            skills_dir: "/nonexistent",
            workspace_root: None,
            bash_user: None,
        }
    }

    #[tokio::test]
    async fn only_an_isolated_run_is_a_child_of_its_host() {
        let pool = test_support::pool().await;
        let lead = test_support::agent(&pool, "lead").await;
        let new = db::NewAgent {
            parent_id: Some(&lead.id),
            system_prompt: Some("Host rules."),
            ..db::NewAgent::new("host")
        };
        let host = db::create_agent(&pool, new).await.unwrap();
        let (events, _rx) = EventBus::channel(16);
        for (snapshot, parent) in [(None, &host.id), (Some(1), &lead.id)] {
            let params = SkillForkParams {
                snapshot,
                ..params(&host, MessageSender::System, "system")
            };
            let Ok((fork, _)) = spawn_skill_fork(&pool, &events, params).await else {
                panic!("skill fork setup failed");
            };
            assert_eq!(fork.parent_id.as_ref(), Some(parent));
            assert_eq!(fork.ephemeral_parent_id.as_ref(), Some(&host.id));
            let rules = snapshot.and(host.system_prompt.as_ref());
            assert_eq!(fork.system_prompt.as_ref(), rules);
            let rows = db::get_history_messages(&pool, &fork.id).await.unwrap();
            let seed = rows[0].content.first_text().unwrap();
            assert!(seed.ends_with("--- PROCEDURE ---\nWrite notes."));
            assert_eq!(seed.contains("those of 'host'"), snapshot.is_some());
        }
    }

    #[tokio::test]
    async fn fork_events_name_the_asker_and_the_fork() {
        let pool = test_support::pool().await;
        let host = test_support::agent(&pool, "host").await;
        sqlx::query("UPDATE agents SET avatar_path = 'host.png' WHERE id = ?")
            .bind(&host.id)
            .execute(&pool)
            .await
            .unwrap();
        let (events, mut rx) = EventBus::channel(16);
        for (asker, label) in [
            (MessageSender::Agent(host.id.clone()), host.id.clone()),
            (MessageSender::User("u1".into()), "user:u1".to_string()),
        ] {
            let params = params(&host, asker, &label);
            let Ok((fork, callback)) = spawn_skill_fork(&pool, &events, params).await else {
                panic!("skill fork setup failed");
            };
            let Ok(SystemEvent::AgentSpawned {
                id,
                ephemeral_parent_id,
                avatar_path,
                ..
            }) = rx.recv().await
            else {
                panic!("expected AgentSpawned first");
            };
            assert_eq!(id, fork.id);
            assert_eq!(ephemeral_parent_id.as_deref(), Some(host.id.as_str()));
            assert_eq!(avatar_path, None, "the host avatar is not inherited");
            let Ok(SystemEvent::CallbackCreated { id, from, to }) = rx.recv().await else {
                panic!("expected CallbackCreated second");
            };
            assert_eq!((id, from, to), (callback.id, label, fork.id));
            while rx.try_recv().is_ok() {}
        }
    }
}

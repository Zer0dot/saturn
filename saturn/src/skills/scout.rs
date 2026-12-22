//! Independent, activity-gated Skill Scout and Tool Scout reviews. Each inherits
//! a snapshot of one persistent agent and terminates via its own system callback.

use crate::db::{self, Agent, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::InterruptMap;
use genai::chat::ChatMessage;
use tokio::sync::broadcast;
use tracing::warn;

mod cadence;
pub use cadence::*;

pub(crate) struct Binding<'a> {
    pub model: Option<&'a str>,
    pub tier: Option<&'a str>,
    pub effort: Option<&'a str>,
}

pub(crate) fn binding<'a>(
    parent: &'a Agent,
    model: Option<&'a str>,
    effort: Option<&'a str>,
) -> Binding<'a> {
    let (model, tier) = match model {
        None | Some("@chat") => (parent.model.as_deref(), parent.model_tier.as_deref()),
        Some("cheap" | "normal" | "powerful") => (None, model),
        Some(_) => (model, None),
    };
    Binding {
        model,
        tier,
        effort: effort.or(parent.reasoning_effort.as_deref()),
    }
}

/// Compact "3d ago" / "5h ago" phrasing for the scout's usage table.
fn age_phrase(now: i64, ts: i64) -> String {
    let secs = now.saturating_sub(ts).max(0);
    match secs {
        s if s >= 86_400 => format!("{}d ago", s / 86_400),
        s if s >= 3_600 => format!("{}h ago", s / 3_600),
        s if s >= 60 => format!("{}m ago", s / 60),
        _ => "just now".to_string(),
    }
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn render_scout_brief_for_evaluation(
    parent_title: &str,
    attached: &[crate::db::AttachedSkill],
    existing: &[(String, String)],
    recent_detaches: &[(String, String, i64)],
    now: i64,
) -> String {
    build_scout_brief(parent_title, attached, existing, recent_detaches, now)
}

/// `- line` per item, or `empty` when there are none.
fn bullets(lines: Vec<String>, empty: &str) -> String {
    if lines.is_empty() {
        return empty.to_string();
    }
    lines.iter().map(|line| format!("- {line}\n")).collect()
}

/// The scout's brief: the parent's loadout with usage data plus the full
/// catalog, so the scout dedups before creating.
fn build_scout_brief(
    parent_title: &str,
    attached: &[crate::db::AttachedSkill],
    existing: &[(String, String)],
    recent_detaches: &[(String, String, i64)],
    now: i64,
) -> String {
    let attached_lines = attached.iter().map(|a| {
        let used = match a.attachment_last_used_at {
            Some(ts) => format!("last used {}, {} use(s)", age_phrase(now, ts), a.use_count),
            None => "never used".to_string(),
        };
        format!(
            "{} — {} [attached by {} {}; {}]",
            a.skill.name,
            a.skill.description,
            a.attached_by.as_str(),
            age_phrase(now, a.attached_at),
            used,
        )
    });
    let recent_lines = recent_detaches
        .iter()
        .map(|(name, rationale, at)| format!("{name} — {rationale} [{}]", age_phrase(now, *at)));
    let skill_lines = existing
        .iter()
        .map(|(name, desc)| format!("{name} — {desc}"));
    format!(
        "[SKILL SCOUT for {parent}]\n\
         You are an ephemeral skill scout — a one-turn reviewer of this agent's recent work, \
         inherited above. You curate the agent's skill loadout (the skills pinned into its \
         system prompt) on its behalf:\n\
         - Evaluate EVERY existing attachment for continued value before considering new ones.\n\
         - RECOMMEND a skill (`recommend_skill`) without attaching when it fits only the current task.\n\
         - ATTACH a catalog skill (`attach_skill`) only with affirmative evidence of repeated or \
         recurring use, or concrete likely-near-term reuse. Do not infer recurrence from the \
         agent's role/title or from one incidental or recently completed task. Do not reattach a \
         recently detached skill without material new relevance evidence.\n\
         - DETACH a clearly stale or irrelevant attachment (`detach_skill`) with a concise, \
         evidence-based `rationale`. Past use alone is not a permanent pin: weigh relevance and \
         recency. Treat explicit user intent in inherited history as strong retention evidence \
         even when a skill says `attached by self`; also retain active-work needs and likely \
         near-term recurrence. Only `attached by user` is a commit-time hard pin; the guard also \
         refuses young attachments and recently used skills.\n\
         - UPDATE a skill this agent owns when its recent work revealed a correction \
         (`update_skill`).\n\
         - CREATE a new skill only for a non-trivial, repeatable procedure the agent carried out \
         that NO existing skill covers (`create_skill`, complete SKILL.md, generically written so \
         ANY agent can reuse it). Create AT MOST ONE skill; prefer attaching or updating an \
         existing one over creating a near-duplicate. Do NOT pass `force` — if `create_skill` \
         warns of a similar skill, accept that and create nothing.\n\
         - If nothing qualifies, change nothing — that's the common, correct outcome.\n\
         {ephemeral}\n\n\
         Currently attached to this agent:\n{attached}\n\n\
         Recent scout detachments (avoid oscillation unless new work changes relevance):\n{recent}\n\n\
         Full canvas catalog (do not duplicate these):\n{skills}",
        parent = parent_title,
        ephemeral = crate::fork_guidance::SCOUT_BRIEF_EPHEMERAL_LINE,
        attached = bullets(attached_lines.collect(), "(none attached)"),
        recent = bullets(recent_lines.collect(), "(none)"),
        skills = bullets(skill_lines.collect(), "(none yet)"),
    )
}

/// Create + seed + wire a scout fork for `parent`; terminates the
/// partial fork on post-creation failure to avoid an orphan.
pub async fn spawn_scout_fork(
    review: Review,
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &InterruptMap,
    workspace: &crate::config::WorkspaceConfig,
    parent: &Agent,
    callback_ping_interval: u64,
) -> Result<String, String> {
    if parent.ephemeral_parent_id.is_some() {
        return Err("Scouts may only review persistent agents".into());
    }
    let kind = review.kind();
    let snapshot_rowid = db::get_latest_history_rowid(pool, &parent.id)
        .await
        .map_err(|e| format!("snapshot rowid read failed: {}", e))?;

    // Re-read Loadout after the turn, retaining tier identity until dispatch.
    let current = db::get_agent(pool, &parent.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("missing scout parent")?;
    let (model, effort) = match kind {
        ScoutKind::Skill => (
            &current.skill_scout_model,
            &current.skill_scout_reasoning_effort,
        ),
        ScoutKind::Tool => (
            &current.tool_scout_model,
            &current.tool_scout_reasoning_effort,
        ),
    };
    let global = if model.is_none() {
        db::get_setting(pool, &format!("{}_model", kind.purpose()))
            .await
            .map_err(|e| e.to_string())?
    } else {
        None
    };
    let choice = binding(
        &current,
        model.as_deref().or(global.as_deref()),
        effort.as_deref(),
    );
    let fork = db::create_ephemeral_agent_with_model_tier(
        pool,
        &format!("{}: {}", kind.purpose().replace('_', "-"), parent.title),
        parent.role.as_deref(),
        parent.parent_id.as_deref(),
        parent.system_prompt.as_deref(),
        choice.model,
        choice.tier,
        choice.effort,
        parent.workstream.as_deref(),
        &parent.id,
        snapshot_rowid,
    )
    .await
    .map_err(|e| format!("create_ephemeral_agent failed: {}", e))?;

    // Mark it a scout BEFORE dispatch so the create_skill carve-out is in place.
    if kind == ScoutKind::Skill {
        if let Err(e) = db::mark_skill_scout(pool, &fork.id).await {
            cleanup(pool, events, workspace, interrupt_map, &fork.id).await;
            return Err(format!("mark_skill_scout failed: {}", e));
        }
    }

    let setup = setup_scout_fork(pool, events, parent, &fork, review, callback_ping_interval).await;
    match setup {
        Ok(()) => Ok(fork.id),
        Err(err_msg) => {
            cleanup(pool, events, workspace, interrupt_map, &fork.id).await;
            Err(err_msg)
        }
    }
}

async fn cleanup(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    workspace: &crate::config::WorkspaceConfig,
    interrupt_map: &InterruptMap,
    fork_id: &str,
) {
    if let Err(e) = crate::lifecycle::terminate(
        pool,
        events,
        workspace,
        interrupt_map,
        fork_id,
        "scout_setup_failed",
    )
    .await
    {
        warn!(fork_id = %fork_id, cleanup_error = %e, "scout: failed to clean up partial fork");
    }
}

async fn skill_brief(pool: &SqlitePool, parent: &Agent) -> Result<String, String> {
    let existing: Vec<(String, String)> = db::list_skills(pool)
        .await
        .map_err(|e| format!("list_skills failed: {}", e))?
        .into_iter()
        .map(|s| (s.name, s.description))
        .collect();
    let attached = db::list_attached_skills(pool, &parent.id)
        .await
        .map_err(|e| format!("list_attached_skills failed: {}", e))?;

    let recent_detaches = db::list_recent_scout_detaches(pool, &parent.id, 10)
        .await
        .map_err(|e| format!("list_recent_scout_detaches failed: {e}"))?;
    let now = chrono::Utc::now().timestamp();
    Ok(build_scout_brief(
        &parent.title,
        &attached,
        &existing,
        &recent_detaches,
        now,
    ))
}

pub enum Review {
    Skill,
    Tool { pins: Vec<(String, String)> },
}

impl Review {
    fn kind(&self) -> ScoutKind {
        match self {
            Self::Skill => ScoutKind::Skill,
            Self::Tool { .. } => ScoutKind::Tool,
        }
    }
}

fn tool_brief(parent: &Agent, pins: &[(String, String)]) -> String {
    let lines = pins.iter().map(|(n, d)| format!("{n} — {d}")).collect();
    let pins = bullets(lines, "(none)");
    let pins = pins.strip_suffix('\n').unwrap_or(&pins);
    format!(
        "[TOOL SCOUT for {parent}]\n\
         Review this agent's recent work and its executable-tool pins, not its skills. Use `browse_tools` \
         for relevant packages. Save a useful tried one-off with `save_tool`; try it before saving. \
         Publish only a self-contained reusable directory, not private files, credentials or history. \
         Save improvements under a new name with `forked_from`, never overwrite a package.\n\
         A fit for the present task? `recommend_tool` without pinning. Ongoing value? `attach_tool`. \
         Remove stale pins with `detach_tool`, or `swap_tool` to a better-fitting fork. Do nothing \
         when the evidence is weak. Do not run packages merely to curate them.\n\
         {ephemeral}\n\nCurrent tool pins:\n{pins}",
        parent = parent.title, ephemeral = crate::fork_guidance::SCOUT_BRIEF_EPHEMERAL_LINE
    )
}

async fn setup_scout_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    parent: &Agent,
    fork: &Agent,
    review: Review,
    callback_ping_interval: u64,
) -> Result<(), String> {
    let kind = review.kind();
    let brief = match review {
        Review::Skill => skill_brief(pool, parent).await?,
        Review::Tool { pins } => tool_brief(parent, &pins),
    };
    // System provenance, not human authorization. Use the conversational
    // role so providers don't hoist this ahead of the inherited history.
    let marker = ChatMessage::user(brief);
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("scout brief insert failed: {}", e))?;

    // System-asker callback: the scout's turn output resolves it, which fires
    // auto-terminate.
    let callback = db::create_callback(
        pool,
        db::NewCallback {
            // Surfaces in list_pending_callbacks.
            purpose: Some(kind.purpose()),
            ..db::NewCallback::new(
                &MessageSender::System,
                Some(&fork.id),
                callback_ping_interval,
            )
        },
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    let trigger = match kind {
        ScoutKind::Skill => "Review the inherited history per your skill-scout brief above. Curate the loadout (attach/detach/update; create at most one new skill), then close with one line summarizing what you did.",
        ScoutKind::Tool => "Review the inherited history per your tool-scout brief above. Curate executable tools only, then close with one status line.",
    }.to_owned();
    let sender = MessageSender::System;
    let msg = db::create_message(
        pool,
        db::NewMessage {
            msg_type: MessageType::CallbackRequest,
            callback_id: Some(&callback.id),
            ..db::NewMessage::new(&sender, &fork.id, &trigger)
        },
    )
    .await
    .map_err(|e| format!("create_message failed: {}", e))?;

    events::emit(events, SystemEvent::agent_spawned(fork));
    events::emit(events, SystemEvent::callback_created(&callback));
    events::emit_message_sent(events, &msg);
    if kind == ScoutKind::Skill {
        events::emit(
            events,
            SystemEvent::SkillScoutRan {
                agent_id: parent.id.clone(),
            },
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_attached(name: &str, by: crate::db::AttachedBy) -> crate::db::AttachedSkill {
        crate::db::AttachedSkill {
            skill: crate::db::Skill {
                name: name.into(),
                description: "Does a thing.".into(),
                when_to_use: None,
                argument_hint: None,
                allowed_tools_json: None,
                source_dir: name.into(),
                disable_model_invocation: false,
                user_invocable: true,
                model: None,
                effort: None,
                created_by_agent_id: None,
                created_at: 0,
                updated_at: 0,
                last_used_at: None,
            },
            attached_at: 0,
            attached_by: by,
            attachment_last_used_at: None,
            use_count: 0,
        }
    }

    #[test]
    fn brief_lists_catalog_curation_rules_and_empty_placeholders() {
        let empty = build_scout_brief("solo", &[], &[], &[], 0);
        for placeholder in [
            "attached to this agent:\n(none attached)\n",
            "changes relevance):\n(none)\n",
            "do not duplicate these):\n(none yet)",
        ] {
            assert!(empty.contains(placeholder), "{placeholder:?}");
        }
        let brief = build_scout_brief(
            "researcher",
            &[],
            &[
                ("release-notes".into(), "Generate notes.".into()),
                ("triage".into(), "Sort bugs.".into()),
            ],
            &[("old-skill".into(), "stale".into(), 0)],
            0,
        );
        for expected in [
            "SKILL SCOUT for researcher",
            "changes relevance):\n- old-skill — stale [just now]\n\n\nFull canvas catalog",
            "create_skill",
            "AT MOST ONE",
            "attach_skill",
            "detach_skill",
            "update_skill",
            "(none attached)",
            "affirmative evidence of repeated or recurring use",
            "Do not infer recurrence from the agent's role/title",
            "one incidental or recently completed task",
            "explicit user intent in inherited history as strong retention evidence",
            "even when a skill says `attached by self`",
            "Only `attached by user` is a commit-time hard pin",
        ] {
            assert!(brief.contains(expected), "{expected}");
        }
        assert!(brief.ends_with(
            "do not duplicate these):\n- release-notes — Generate notes.\n- triage — Sort bugs.\n"
        ));
    }

    #[tokio::test]
    async fn tool_brief_ends_with_the_pin_list() {
        let pool = crate::test_support::pool().await;
        let parent = crate::test_support::agent(&pool, "parent").await;
        let pins = [("a".into(), "x".into()), ("b".into(), "y".into())];
        for (pins, expected) in [
            (&pins[..], "Current tool pins:\n- a — x\n- b — y"),
            (&[], "Current tool pins:\n(none)"),
        ] {
            assert!(tool_brief(&parent, pins).ends_with(expected), "{expected}");
        }
    }

    /// The attached table is the scout's detach-decision input: it must carry
    /// per-attachment provenance, age, and usage.
    #[test]
    fn brief_attached_table_carries_usage_data() {
        let day = 86_400;
        let mut used = stub_attached("release-notes", crate::db::AttachedBy::Scout);
        used.attached_at = 0;
        used.attachment_last_used_at = Some(2 * day);
        used.use_count = 3;
        let idle = stub_attached("stale-skill", crate::db::AttachedBy::User);
        let brief = build_scout_brief("researcher", &[used, idle], &[], &[], 5 * day);
        assert!(brief.contains(
            "attached to this agent:\n\
             - release-notes — Does a thing. [attached by scout 5d ago; last used 3d ago, 3 use(s)]\n\
             - stale-skill — Does a thing. [attached by user 5d ago; never used]\n\n\n\
             Recent scout detachments"
        ));
    }

    #[test]
    fn age_phrase_buckets() {
        assert_eq!(age_phrase(100, 90), "just now");
        assert_eq!(age_phrase(4_000, 100), "1h ago");
        assert_eq!(age_phrase(200_000, 0), "2d ago");
        assert_eq!(age_phrase(500, 300), "3m ago");
    }

    #[tokio::test]
    async fn scout_fork_events_name_the_system_asker() {
        let pool = crate::test_support::pool().await;
        let parent = crate::test_support::agent(&pool, "parent").await;
        sqlx::query("UPDATE agents SET avatar_path = 'parent.png' WHERE id = ?")
            .bind(&parent.id)
            .execute(&pool)
            .await
            .unwrap();
        let fork = db::create_ephemeral_agent(
            &pool, "scout", None, None, None, None, None, None, &parent.id, None,
        )
        .await
        .unwrap();
        let (events, mut rx) = broadcast::channel(16);
        let review = Review::Tool { pins: Vec::new() };
        setup_scout_fork(&pool, &events, &parent, &fork, review, 0)
            .await
            .unwrap();
        let Ok(SystemEvent::AgentSpawned {
            id,
            ephemeral_parent_id,
            avatar_path,
            ..
        }) = rx.recv().await
        else {
            panic!("expected AgentSpawned first");
        };
        assert_eq!((id, avatar_path), (fork.id.clone(), None));
        assert_eq!(ephemeral_parent_id, Some(parent.id));
        let Ok(SystemEvent::CallbackCreated { from, to, .. }) = rx.recv().await else {
            panic!("expected CallbackCreated second");
        };
        assert_eq!((from.as_str(), to), ("system", fork.id));
    }
}

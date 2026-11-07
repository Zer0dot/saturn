//! Skill scout — a Hermes-style ephemeral fork that reviews a parent's
//! recent work and curates its skill loadout (attach/detach/update, plus at
//! most one create) on its behalf.
//!
//! `ScoutTracker`/`note_activity`/`tick` track an in-memory activity-gated
//! fire counter (resets on restart). `spawn_scout_fork` creates the fork +
//! a scout marker unlocking the curation tools, attributed to the PARENT.

use crate::db::{self, Agent, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::InterruptMap;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::warn;

/// Per-parent fire state, in-memory only (restart resets counters — fine for
/// an opportunistic feature). Fields private; type public only for the alias.
#[derive(Default)]
pub struct ScoutState {
    /// Completed turns since the last fire.
    turns_since: u32,
    /// Did the parent do substantive work (≥1 tool-using turn) since the
    /// last fire? Gates firing so pure-chatter intervals don't spawn scouts.
    did_work_since: bool,
}

/// Shared activity tracker, keyed by **persistent** agent id (forks excluded
/// at call sites) so the map stays bounded by the live-agent count.
pub type ScoutTracker = Arc<Mutex<HashMap<String, ScoutState>>>;

/// Construct an empty tracker for the dispatcher to own and clone into executors.
pub fn new_tracker() -> ScoutTracker {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Raw model pick: per-agent override → canvas default, verbatim. Split
/// from [`resolve_scout_model_value`] so a raw alias survives tier resolution.
pub fn pick_scout_model(per_agent_override: Option<String>, default: &str) -> String {
    per_agent_override.unwrap_or_else(|| default.to_string())
}

/// Concrete model for a scout fork: override-or-default, then tier keyword
/// resolved via the tier table (raw aliases pass through — the scout is the
/// only agent whose default may be a bare tier keyword).
pub fn resolve_scout_model_value(
    per_agent_override: Option<String>,
    default: &str,
    tiers: &crate::config::ResolvedTiers,
) -> String {
    let picked = pick_scout_model(per_agent_override, default);
    match picked.as_str() {
        "cheap" => tiers.cheap.clone(),
        "normal" => tiers.normal.clone(),
        "powerful" => tiers.powerful.clone(),
        _ => picked,
    }
}

/// Effort for a scout fork: per-agent override → the parent's own effort
/// (`None` there = global default at dispatch, like any agent).
pub fn resolve_scout_effort(
    per_agent_override: Option<String>,
    parent_effort: Option<&str>,
) -> Option<String> {
    per_agent_override.or_else(|| parent_effort.map(str::to_string))
}

/// Fork-spawn config for `parent`'s next scout, read fresh from the DB at
/// fire time so a mid-turn PUT (overrides or agent effort) wins over the
/// dispatched snapshot; on read failure the snapshot is the fallback.
pub async fn resolve_scout_overrides(
    pool: &SqlitePool,
    parent: &Agent,
    default_model: &str,
    tiers: &crate::config::ResolvedTiers,
) -> (String, Option<String>) {
    let (model_override, effort_override, agent_effort) = match db::get_skill_scout_overrides(
        pool, &parent.id,
    )
    .await
    {
        Ok(o) => o,
        Err(e) => {
            warn!(agent_id = %parent.id, error = %e, "skill scout: overrides read failed, falling back");
            (None, None, parent.reasoning_effort.clone())
        }
    };
    let model = resolve_scout_model_value(model_override, default_model, tiers);
    let effort = resolve_scout_effort(effort_override, agent_effort.as_deref());
    (model, effort)
}

/// Record that `agent_id` did substantive work (≥1 tool call) this turn.
/// Persistent agents only — fork ids are unique and would leak the map.
pub fn note_activity(tracker: &ScoutTracker, agent_id: &str) {
    if let Ok(mut map) = tracker.lock() {
        map.entry(agent_id.to_string()).or_default().did_work_since = true;
    }
}

/// Tick the per-agent counter at turn end; returns `true` when `interval`
/// turns elapsed AND work happened since the last fire (resets both then).
pub fn tick(tracker: &ScoutTracker, agent_id: &str, interval: u32) -> bool {
    if interval == 0 {
        return false;
    }
    let Ok(mut map) = tracker.lock() else {
        return false;
    };
    let st = map.entry(agent_id.to_string()).or_default();
    st.turns_since = st.turns_since.saturating_add(1);
    if st.turns_since >= interval && st.did_work_since {
        st.turns_since = 0;
        st.did_work_since = false;
        true
    } else {
        false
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

/// The scout's brief — a `from_label='system'` seed row (distinct from
/// ask_agent/schedule guidance). Carries the parent's loadout with usage data
/// (curation inputs) plus the full catalog so the scout dedups before creating
/// (create_skill's similarity guard is the backstop).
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

fn build_scout_brief(
    parent_title: &str,
    attached: &[crate::db::AttachedSkill],
    existing: &[(String, String)],
    recent_detaches: &[(String, String, i64)],
    now: i64,
) -> String {
    let mut attached_block = String::new();
    if attached.is_empty() {
        attached_block.push_str("(none attached)");
    } else {
        for a in attached {
            let used = match a.attachment_last_used_at {
                Some(ts) => format!("last used {}, {} use(s)", age_phrase(now, ts), a.use_count),
                None => "never used".to_string(),
            };
            attached_block.push_str(&format!(
                "- {} — {} [attached by {} {}; {}]\n",
                a.skill.name,
                a.skill.description,
                a.attached_by.as_str(),
                age_phrase(now, a.attached_at),
                used,
            ));
        }
    }
    let mut recent_block = String::new();
    if recent_detaches.is_empty() {
        recent_block.push_str("(none)");
    } else {
        for (name, rationale, at) in recent_detaches {
            recent_block.push_str(&format!(
                "- {} — {} [{}]\n",
                name,
                rationale,
                age_phrase(now, *at)
            ));
        }
    }
    let mut skills_block = String::new();
    if existing.is_empty() {
        skills_block.push_str("(none yet)");
    } else {
        for (name, desc) in existing {
            skills_block.push_str(&format!("- {} — {}\n", name, desc));
        }
    }
    format!(
        "[SKILL SCOUT for {parent}]\n\
         You are an ephemeral skill scout — a one-turn reviewer of this agent's recent work, \
         inherited above. You curate the agent's skill loadout (the skills pinned into its \
         system prompt) on its behalf:\n\
         - Evaluate EVERY existing attachment for continued value before considering new ones.\n\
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
        attached = attached_block,
        recent = recent_block,
        skills = skills_block,
    )
}

/// Create + seed + wire a skill-scout fork for `parent`; terminates the
/// partial fork on post-creation failure to avoid an orphan. `model` and
/// `reasoning_effort` are stored verbatim and resolved like any agent's.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_scout_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &InterruptMap,
    workspace: &crate::config::WorkspaceConfig,
    parent: &Agent,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    callback_ping_interval: u64,
) -> Result<String, String> {
    let snapshot_rowid = db::get_latest_history_rowid(pool, &parent.id)
        .await
        .map_err(|e| format!("snapshot rowid read failed: {}", e))?;

    let fork = db::create_ephemeral_agent(
        pool,
        &format!("skill-scout: {}", parent.title),
        parent.role.as_deref(),
        parent.parent_id.as_deref(),
        parent.system_prompt.as_deref(),
        model,
        reasoning_effort,
        parent.workstream.as_deref(),
        &parent.id,
        snapshot_rowid,
    )
    .await
    .map_err(|e| format!("create_ephemeral_agent failed: {}", e))?;

    // Mark it a scout BEFORE dispatch so the create_skill carve-out is in place.
    if let Err(e) = db::mark_skill_scout(pool, &fork.id).await {
        cleanup(pool, events, workspace, interrupt_map, &fork.id).await;
        return Err(format!("mark_skill_scout failed: {}", e));
    }

    let setup = setup_scout_fork(pool, events, parent, &fork, callback_ping_interval).await;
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

async fn setup_scout_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    parent: &Agent,
    fork: &Agent,
    callback_ping_interval: u64,
) -> Result<(), String> {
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
    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(build_scout_brief(
            &parent.title,
            &attached,
            &existing,
            &recent_detaches,
            now,
        )),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("scout brief insert failed: {}", e))?;

    // System-asker callback: the scout's turn output resolves it, which fires
    // auto-terminate.
    let callback = db::create_callback(
        pool,
        &MessageSender::System,
        Some(&fork.id),
        callback_ping_interval,
        None, // target_user
        None, // question
        None, // options
        None,
        Some("skill_scout"), // purpose — surfaces in list_pending_callbacks
        None,                // purpose_ref
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    let trigger = "Review the inherited history per your skill-scout brief above. Curate the \
                   loadout (attach/detach/update; create at most one new skill), then close with \
                   one line summarizing what you did."
        .to_string();
    let sender = MessageSender::System;
    let msg = db::create_message(
        pool,
        &sender,
        &fork.id,
        MessageType::CallbackRequest,
        db::Urgency::Normal,
        None,
        &trigger,
        Some(&callback.id),
        None,
    )
    .await
    .map_err(|e| format!("create_message failed: {}", e))?;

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
            from: "system".to_string(),
            to: fork.id.clone(),
        },
    );
    events::emit(
        events,
        SystemEvent::MessageSent {
            id: msg.id.clone(),
            sender,
            to: fork.id.clone(),
            workstream: None,
            msg_type: MessageType::CallbackRequest.as_str().to_string(),
            urgency: "normal".to_string(),
            payload: trigger,
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    // Observability: correlate with skill.created (same parent) for hit rate.
    events::emit(
        events,
        SystemEvent::SkillScoutRan {
            agent_id: parent.id.clone(),
        },
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_fires_only_after_interval_and_with_work() {
        let t = new_tracker();
        // No work → never fires, even past the interval.
        for _ in 0..5 {
            assert!(!tick(&t, "a", 3));
        }
        // Test with a fresh agent so the interval/work gate is exercised cleanly.
        note_activity(&t, "b");
        assert!(!tick(&t, "b", 3)); // turns=1
        assert!(!tick(&t, "b", 3)); // turns=2
        assert!(tick(&t, "b", 3)); // turns=3 + work → fire
                                   // Reset after fire: needs another interval + fresh work.
        assert!(!tick(&t, "b", 3)); // turns=1, did_work reset → no
    }

    #[test]
    fn pick_scout_model_prefers_override_verbatim() {
        // Verbatim pick; tier resolution happens in resolve_scout_model_value.
        assert_eq!(
            pick_scout_model(Some("claude-haiku-4-5".into()), "cheap"),
            "claude-haiku-4-5"
        );
        assert_eq!(pick_scout_model(Some("cheap".into()), "powerful"), "cheap");
        // No override → canvas default.
        assert_eq!(pick_scout_model(None, "cheap"), "cheap");
    }

    fn test_tiers() -> crate::config::ResolvedTiers {
        crate::config::ResolvedTiers {
            cheap: "openai::kimi-k2.6".into(),
            normal: "claude-sonnet-4-6".into(),
            powerful: "claude-opus-4-8".into(),
            default_model: "openai::kimi-k2.6".into(),
            cheap_alias: "kimi-k2.6".into(),
            normal_alias: "claude-sonnet-4-6".into(),
            powerful_alias: "claude-opus-4-8".into(),
            default_tier: "cheap".into(),
            reasoning_effort: "medium".into(),
            efforts: Default::default(),
        }
    }

    #[test]
    fn resolve_scout_model_value_resolves_tier_keywords() {
        let tiers = test_tiers();
        // Regression pin: default "cheap" must resolve to a concrete model,
        // not reach genai as the bare keyword "cheap".
        assert_eq!(
            resolve_scout_model_value(None, "cheap", &tiers),
            "openai::kimi-k2.6"
        );
        // A per-agent tier override resolves through the tier table too.
        assert_eq!(
            resolve_scout_model_value(Some("powerful".into()), "cheap", &tiers),
            "claude-opus-4-8"
        );
    }

    #[test]
    fn resolve_scout_model_value_passes_non_tier_through() {
        let tiers = test_tiers();
        // A bare model-id override is not a tier keyword → passes through
        // untouched (the dispatcher's resolve_agent_model handles ids).
        assert_eq!(
            resolve_scout_model_value(Some("claude-haiku-4-5".into()), "cheap", &tiers),
            "claude-haiku-4-5"
        );
        // A namespaced genai model passes through as well.
        assert_eq!(
            resolve_scout_model_value(Some("openai::gpt-4o".into()), "cheap", &tiers),
            "openai::gpt-4o"
        );
    }

    #[test]
    fn resolve_scout_effort_override_wins_else_inherits_parent() {
        assert_eq!(
            resolve_scout_effort(Some("low".into()), Some("high")),
            Some("low".into())
        );
        // No override → the scout runs at the parent's effort (today's default).
        assert_eq!(
            resolve_scout_effort(None, Some("high")),
            Some("high".into())
        );
        // Neither set → None on the fork row = global default at dispatch.
        assert_eq!(resolve_scout_effort(None, None), None);
    }

    #[test]
    fn tick_interval_zero_never_fires() {
        let t = new_tracker();
        note_activity(&t, "a");
        assert!(!tick(&t, "a", 0));
    }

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
    fn brief_lists_existing_skills_and_curation_instructions() {
        let brief = build_scout_brief(
            "researcher",
            &[],
            &[("release-notes".into(), "Generate notes.".into())],
            &[],
            0,
        );
        assert!(brief.contains("SKILL SCOUT for researcher"));
        assert!(brief.contains("release-notes — Generate notes."));
        assert!(brief.contains("do not duplicate"));
        assert!(brief.contains("create_skill"));
        assert!(brief.contains("AT MOST ONE"));
        // Curation verbs must all be named.
        assert!(brief.contains("attach_skill"));
        assert!(brief.contains("detach_skill"));
        assert!(brief.contains("update_skill"));
        assert!(brief.contains("(none attached)"));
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
        assert!(brief.contains("release-notes — Does a thing."));
        assert!(brief.contains("attached by scout 5d ago"));
        assert!(brief.contains("last used 3d ago, 3 use(s)"));
        assert!(brief.contains("attached by user"));
        assert!(brief.contains("never used"));
    }

    #[test]
    fn brief_handles_no_existing_skills() {
        let brief = build_scout_brief("solo", &[], &[], &[], 0);
        assert!(brief.contains("(none yet)"));
    }

    #[test]
    fn age_phrase_buckets() {
        assert_eq!(age_phrase(100, 90), "just now");
        assert_eq!(age_phrase(4_000, 100), "1h ago");
        assert_eq!(age_phrase(200_000, 0), "2d ago");
        assert_eq!(age_phrase(500, 300), "3m ago");
    }

    #[test]
    fn brief_requires_affirmative_attach_evidence_and_distinguishes_user_intent() {
        let brief = build_scout_brief("owner", &[], &[], &[], 0);
        assert!(brief.contains("affirmative evidence of repeated or recurring use"));
        assert!(brief.contains("Do not infer recurrence from the agent's role/title"));
        assert!(brief.contains("one incidental or recently completed task"));
        assert!(brief
            .contains("explicit user intent in inherited history as strong retention evidence"));
        assert!(brief.contains("even when a skill says `attached by self`"));
        assert!(brief.contains("Only `attached by user` is a commit-time hard pin"));
    }
}

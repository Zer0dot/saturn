//! Skill scout — a Hermes-style ephemeral fork that reviews a parent agent's
//! recent work and may author a skill on the parent's behalf.
//!
//! Spec: (private notes).
//!
//! Two pieces live here:
//!   - [`ScoutTracker`] + [`note_activity`] / [`tick`] — the in-memory,
//!     activity-gated fire counter (shared from the dispatcher into each
//!     executor, like `InterruptMap`). Resets on restart by design.
//!   - [`spawn_scout_fork`] — creates the scout fork, mirroring the ephemeral
//!     schedule-fire spawn (snapshot inheritance, System-asker callback,
//!     auto-terminate), plus the scout marker that unlocks `create_skill`.
//!
//! The scout authors via the normal `create_skill` tool (granted a narrow
//! ephemeral carve-out), which attributes the skill to the PARENT and drops a
//! one-line notice into the parent's history. The scout itself just reviews,
//! optionally creates one skill, then resolves its callback and terminates.

use crate::db::{self, Agent, MessageSender, MessageType, SqlitePool};
use crate::events::{self, SystemEvent};
use crate::InterruptMap;
use genai::chat::{ChatMessage, ChatRole, MessageContent};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::warn;

/// Per-parent fire state. In-memory only — a restart resets the counters,
/// which is fine for an opportunistic background feature. Fields are private;
/// the type is public only because it appears in the [`ScoutTracker`] alias.
#[derive(Default)]
pub struct ScoutState {
    /// Completed turns since the last fire.
    turns_since: u32,
    /// Did the parent do substantive work (≥1 tool-using turn) since the last
    /// fire? Gates firing so pure-chatter intervals don't spawn useless scouts.
    did_work_since: bool,
}

/// Shared activity tracker, keyed by **persistent** agent id. Only persistent
/// agents are ever inserted (forks are excluded at the call sites) so the map
/// stays bounded by the live-agent count.
pub type ScoutTracker = Arc<Mutex<HashMap<String, ScoutState>>>;

/// Construct an empty tracker for the dispatcher to own and clone into executors.
pub fn new_tracker() -> ScoutTracker {
    Arc::new(Mutex::new(HashMap::new()))
}

/// The raw model selection for a scout fork: per-agent `skill_scout_model`
/// override → canvas `default`. Returned verbatim; [`resolve_scout_model_value`]
/// then turns a tier keyword into a concrete model. Kept separate so a raw-alias
/// override survives the tier-resolution step instead of being dropped.
pub fn pick_scout_model(per_agent_override: Option<String>, default: &str) -> String {
    per_agent_override.unwrap_or_else(|| default.to_string())
}

/// The concrete model string to store on a scout fork. Picks the override-or-
/// default ([`pick_scout_model`]), then resolves a tier keyword
/// (`cheap`/`normal`/`powerful`) through the tier table. A raw alias or
/// namespaced model passes through untouched — the dispatcher's
/// `resolve_agent_model` handles those, but it does NOT understand tier
/// keywords, so storing a bare tier keyword would reach genai verbatim and
/// fail the turn. The scout is the only agent whose configured default is a
/// tier keyword, which is why this resolution lives here and not at dispatch.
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

/// Record that `agent_id` did substantive work this turn (issued ≥1 tool call).
/// Call only for persistent agents — forks must not create entries (their ids
/// are unique and would leak the map).
pub fn note_activity(tracker: &ScoutTracker, agent_id: &str) {
    if let Ok(mut map) = tracker.lock() {
        map.entry(agent_id.to_string()).or_default().did_work_since = true;
    }
}

/// Tick the per-agent counter at turn end. Returns `true` when the scout should
/// fire: `interval` turns elapsed AND substantive work happened since the last
/// fire. Firing resets both counters. Call only for persistent agents.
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

/// The scout's brief — a `from_label='system'` seed row distinct from
/// `ask_agent`/schedule fork guidance. Carries the existing-skills list inline
/// so the scout dedups before attempting (the create_skill similarity guard is
/// the backstop).
fn build_scout_brief(parent_title: &str, existing: &[(String, String)]) -> String {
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
         inherited above. Look for a non-trivial, repeatable procedure the agent carried out that \
         an existing skill does NOT already cover.\n\
         - If you find one, capture it by calling `create_skill` with a complete SKILL.md \
         (frontmatter + a generically-written body so ANY agent can reuse it — not tied to this \
         conversation's specifics). Create AT MOST ONE skill.\n\
         - Do NOT pass `force`. If `create_skill` warns that a similar skill already exists, accept \
         that and create nothing.\n\
         - If nothing qualifies, create nothing — that's the common, correct outcome.\n\
         When done (whether or not you created a skill), call `send_message` with your callback_id \
         to finish. You terminate after responding.\n\n\
         Existing skills (do not duplicate these):\n{skills}",
        parent = parent_title,
        skills = skills_block,
    )
}

/// Create + seed + wire a skill-scout fork for `parent`. Mirrors the ephemeral
/// schedule-fire spawn. Returns the scout fork's id on success. On any
/// post-creation failure, terminates the partial fork to avoid an orphan.
///
/// `model` is the scout's model alias, stored verbatim on the fork (per-agent
/// override → canvas default) and resolved at dispatch like any agent's model;
/// `None` lets the fork fall back to the global default.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_scout_fork(
    pool: &SqlitePool,
    events: &broadcast::Sender<SystemEvent>,
    interrupt_map: &InterruptMap,
    workspace: &crate::config::WorkspaceConfig,
    parent: &Agent,
    model: Option<&str>,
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
        parent.reasoning_effort.as_deref(),
        parent.workstream.as_deref(),
        &parent.id,
        snapshot_rowid,
    )
    .await
    .map_err(|e| format!("create_ephemeral_agent failed: {}", e))?;

    // Mark it a scout BEFORE it can be dispatched, so the create_skill carve-out
    // is in place by the time the dispatcher builds its ToolContext.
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

    let marker = ChatMessage {
        role: ChatRole::System,
        content: MessageContent::from_text(build_scout_brief(&parent.title, &existing)),
        options: None,
    };
    db::append_history_message(pool, &fork.id, &marker, None, Some("system"))
        .await
        .map_err(|e| format!("scout brief insert failed: {}", e))?;

    // System-asker spawn callback: resolving it (the scout's send_message ack)
    // fires auto_terminate_after_callback.
    let callback = db::create_callback(
        pool,
        &MessageSender::System,
        Some(&fork.id),
        callback_ping_interval,
        None,                // target_user
        None,                // question
        None,                // options
        Some("skill_scout"), // purpose — surfaces in list_pending_callbacks
        None,                // purpose_ref
    )
    .await
    .map_err(|e| format!("create_callback failed: {}", e))?;

    db::set_agent_spawn_callback_id(pool, &fork.id, &callback.id)
        .await
        .map_err(|e| format!("set_agent_spawn_callback_id failed: {}", e))?;

    let trigger = "Review the inherited history per your skill-scout brief above. Author at most \
                   one skill if warranted, then call send_message with your callback_id to finish."
        .to_string();
    let sender = MessageSender::System;
    let msg = db::create_message(
        pool,
        &sender,
        &fork.id,
        MessageType::CallbackRequest,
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
            payload: trigger,
            created_at: msg.created_at,
            attachments: Vec::new(),
        },
    );
    // Observability: a scout was dispatched for this parent. Correlate with
    // `skill.created` (same parent as agent_id) to read the hit rate.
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
        // Work recorded, but interval not yet reached since the (nonexistent)
        // last fire — counter kept climbing above, so it already passed 3.
        // Use a fresh agent to test the gate cleanly.
        note_activity(&t, "b");
        assert!(!tick(&t, "b", 3)); // turns=1
        assert!(!tick(&t, "b", 3)); // turns=2
        assert!(tick(&t, "b", 3)); // turns=3 + work → fire
                                   // Reset after fire: needs another interval AND fresh work.
        assert!(!tick(&t, "b", 3)); // turns=1, did_work reset → no
    }

    #[test]
    fn pick_scout_model_prefers_override_verbatim() {
        // The pick step is verbatim; tier resolution happens in
        // resolve_scout_model_value, which is what lets a raw-alias override
        // survive while a tier-keyword default still gets resolved.
        assert_eq!(pick_scout_model(Some("haiku".into()), "cheap"), "haiku");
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
            cheap_alias: "kimi".into(),
            normal_alias: "sonnet".into(),
            powerful_alias: "opus".into(),
            default_tier: "cheap".into(),
            reasoning_effort: "medium".into(),
        }
    }

    #[test]
    fn resolve_scout_model_value_resolves_tier_keywords() {
        let tiers = test_tiers();
        // The live bug: default "cheap" (no override) must resolve to a
        // concrete model, not reach genai as the bare keyword "cheap".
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
        // A raw-alias override is not a tier keyword → passes through untouched
        // (the dispatcher's resolve_agent_model handles aliases).
        assert_eq!(
            resolve_scout_model_value(Some("haiku".into()), "cheap", &tiers),
            "haiku"
        );
        // A namespaced genai model passes through as well.
        assert_eq!(
            resolve_scout_model_value(Some("openai::gpt-4o".into()), "cheap", &tiers),
            "openai::gpt-4o"
        );
    }

    #[test]
    fn tick_interval_zero_never_fires() {
        let t = new_tracker();
        note_activity(&t, "a");
        assert!(!tick(&t, "a", 0));
    }

    #[test]
    fn brief_lists_existing_skills_and_dedup_instruction() {
        let brief = build_scout_brief(
            "researcher",
            &[("release-notes".into(), "Generate notes.".into())],
        );
        assert!(brief.contains("SKILL SCOUT for researcher"));
        assert!(brief.contains("release-notes — Generate notes."));
        assert!(brief.contains("do not duplicate"));
        assert!(brief.contains("create_skill"));
        assert!(brief.contains("AT MOST ONE"));
    }

    #[test]
    fn brief_handles_no_existing_skills() {
        let brief = build_scout_brief("solo", &[]);
        assert!(brief.contains("(none yet)"));
    }
}

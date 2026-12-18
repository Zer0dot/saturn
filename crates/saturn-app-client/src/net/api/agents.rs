use saturn_app_client::surfaces::loadout::{Scout, ScoutConfig, Scouts};
use serde::{Deserialize, Serialize};

use super::{api_call, api_call_unit, get, post, put, BASE_URL};

/// Create a new agent via POST /agents. Returns the server-assigned agent.
/// `model: None` omits the field (tier default); `Some` sends an override.
pub async fn create_agent(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<AgentResponse, String> {
    create_bound_agent(title, system_prompt, model, None, reasoning_effort).await
}

/// `create_agent` that may bind a symbolic `model_tier` instead of a pin.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub async fn create_bound_agent(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<AgentResponse, String> {
    let body = create_agent_body(title, system_prompt, model, model_tier, reasoning_effort);
    api_call(
        post(&format!("{BASE_URL}/agents")),
        Some(&body),
        "create_agent",
        // Verbose: propagates 409 `name_collision` for inline error message.
        true,
    )
    .await
}

pub fn create_agent_body(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    let mut body = serde_json::json!({ "title": title });
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    if let Some(m) = model {
        body["model"] = serde_json::json!(m);
    }
    if let Some(tier) = model_tier {
        body["model_tier"] = serde_json::json!(tier);
    }
    if let Some(e) = reasoning_effort {
        body["reasoning_effort"] = serde_json::json!(e);
    }
    body
}

type ScoutUpdates<'a> = Scouts<ScoutConfig<Option<Option<&'a str>>>>;

/// Update an existing agent via PUT /agents/{id}. Partial update.
/// Tri-state model/effort/scout fields: outer `None` omits the field
/// (unchanged), `Some(None)` sends null (clear to default), `Some(Some(v))`
/// sets it.
pub async fn update_agent(
    id: &str,
    title: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<Option<&str>>,
    model_tier: Option<Option<&str>>,
    reasoning_effort: Option<Option<&str>>,
    scouts: ScoutUpdates<'_>,
) -> Result<AgentResponse, String> {
    let mut body = update_agent_body(title, system_prompt, model, reasoning_effort, scouts);
    if let Some(tier) = model_tier {
        body["model_tier"] = serde_json::json!(tier);
    }
    api_call(
        put(&format!("{BASE_URL}/agents/{id}")),
        Some(&body),
        "update_agent",
        true,
    )
    .await
}

/// PUT body builder: an un-hydrated save must omit the model fields entirely,
/// or the server reads null as "clear the override".
fn update_agent_body(
    title: Option<&str>,
    system_prompt: Option<&str>,
    model: Option<Option<&str>>,
    reasoning_effort: Option<Option<&str>>,
    scouts: ScoutUpdates<'_>,
) -> serde_json::Value {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    if let Some(sp) = system_prompt {
        body["system_prompt"] = serde_json::json!(sp);
    }
    if let Some(inner) = model {
        body["model"] = serde_json::json!(inner);
    }
    if let Some(inner) = reasoning_effort {
        body["reasoning_effort"] = serde_json::json!(inner);
    }
    for kind in Scout::ALL {
        let scout = &scouts[kind];
        if let Some(model) = scout.model {
            body[format!("{}_scout_model", kind.slug())] = serde_json::json!(model);
        }
        if let Some(effort) = scout.effort {
            body[format!("{}_scout_reasoning_effort", kind.slug())] = serde_json::json!(effort);
        }
    }
    body
}

/// Fork an ephemeral ask into a persistent agent inheriting its full history;
/// omitted `title` auto-derives `"<source> (continued)"`. Verbose so
/// `agent_cap_reached`/`name_collision` errors reach the caller.
pub async fn continue_conversation(
    fork_id: &str,
    title: Option<&str>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    api_call(
        post(&format!("{BASE_URL}/agents/{fork_id}/continue")),
        Some(&body),
        "continue_conversation",
        true,
    )
    .await
}

/// Clone a live persistent agent (config, history + duplicate notice, and
/// integration/skill attachments); omitted `title` auto-derives
/// `"<source> (copy)"`. `up_to_seq` bounds the copied history (inclusive) —
/// the fork-from-message case. Verbose so cap/collision errors reach the caller.
pub async fn duplicate_agent(
    agent_id: &str,
    title: Option<&str>,
    up_to_seq: Option<i64>,
) -> Result<AgentResponse, String> {
    let mut body = serde_json::json!({});
    if let Some(t) = title {
        body["title"] = serde_json::json!(t);
    }
    if let Some(s) = up_to_seq {
        body["up_to_seq"] = serde_json::json!(s);
    }
    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/duplicate")),
        Some(&body),
        "duplicate_agent",
        true,
    )
    .await
}

/// Sender-owned rewind; ordinary human messages only. Never automatically resends.
#[cfg(feature = "ui-production")]
pub async fn rewind_owned_message(agent_id: &str, message_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!(
            "{BASE_URL}/agents/{agent_id}/history/{message_id}/rewind"
        )),
        None,
        "rewind_owned_message",
        true,
    )
    .await
}

/// Administrative legacy reset; stops the turn, drains the queue, and deletes from `from_seq`.
pub async fn revert_agent(agent_id: &str, from_seq: i64) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/revert")),
        Some(&serde_json::json!({ "from_seq": from_seq })),
        "revert_agent",
        true,
    )
    .await
}

/// User-facing message for a revert failure.
pub fn revert_error_message(e: &str) -> String {
    if e.contains("revert_timeout") {
        "Agent is still finishing its turn — try again in a moment.".to_string()
    } else if e.contains("revert_target_terminated") {
        "Can't reset a terminated agent — restore it first.".to_string()
    } else if e.contains("revert_target_is_ephemeral_fork") {
        "Forks can't be reset.".to_string()
    } else if e.contains("revert_target_not_found") {
        "Agent no longer exists.".to_string()
    } else if e.contains("invalid_from_seq") {
        "This message can't anchor a reset.".to_string()
    } else if e.contains("revert_anchor_changed") {
        "History changed while resetting — refresh and try again.".to_string()
    } else {
        format!("Reset failed: {e}")
    }
}

/// User-facing message for a duplicate failure; mirrors `restore_error_message`.
pub fn duplicate_error_message(e: &str) -> String {
    if e.contains("name_collision") {
        "Can't duplicate — no free name. Rename the agent and retry.".to_string()
    } else if e.contains("agent_cap_reached") {
        "Agent cap reached — terminate an agent to make room.".to_string()
    } else if e.contains("duplicate_source_terminated") {
        "Can't duplicate a terminated agent — restore it first.".to_string()
    } else if e.contains("duplicate_source_is_ephemeral_fork") {
        "Forks can't be duplicated — use Continue Conversation instead.".to_string()
    } else if e.contains("duplicate_source_not_found") {
        "Agent no longer exists.".to_string()
    } else {
        format!("Duplicate failed: {e}")
    }
}

/// User-facing message for a `create_bound_agent` failure. Only a definite
/// 4xx rejection means no agent exists; anything else may have created one.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub fn create_error_message(e: &str) -> String {
    const AMBIGUOUS: &str =
        "Could not confirm agent creation. Draft kept; inspect the agent list before retrying.";
    let Some((status, body)) = e
        .strip_prefix("create_agent returned ")
        .and_then(|rest| rest.split_once(": "))
    else {
        return AMBIGUOUS.to_string();
    };
    let Ok(status) = status.parse::<u16>() else {
        return AMBIGUOUS.to_string();
    };
    if !(400..500).contains(&status) || status == 408 {
        return AMBIGUOUS.to_string();
    }
    let body: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let field = |key: &str| {
        body.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if field("code") == Some("agent_cap_reached") {
        return "Agent limit reached — terminate agents or raise the cap. Draft kept.".to_string();
    }
    match field("error").or(field("code")) {
        Some(reason) => format!(
            "Agent not created: {}. Draft kept.",
            reason.trim_end_matches('.')
        ),
        None => format!("Agent not created (HTTP {status}). Draft kept."),
    }
}

/// Crop state over the original avatar image: `x`/`y` = crop-square top-left
/// in source-image pixels; `zoom` >= 1 over the minimum "cover" zoom.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AvatarTransform {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

#[derive(Debug, Deserialize)]
pub struct AgentResponse {
    pub id: String,
    /// Canonical GET/PUT title; optional to tolerate older responses.
    #[cfg(feature = "ui-production")]
    #[serde(default)]
    pub title: Option<String>,
    /// Spawn lineage; used to re-link a restored off-canvas node's spawn edge.
    #[serde(default)]
    pub parent_id: Option<String>,
    #[allow(dead_code)]
    pub status: String,
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_tier: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub skill_scout_model: Option<String>,
    #[serde(default)]
    pub skill_scout_reasoning_effort: Option<String>,
    #[cfg(feature = "ui-production")]
    pub tool_scout_model: Option<String>,
    #[cfg(feature = "ui-production")]
    pub tool_scout_reasoning_effort: Option<String>,
    #[cfg(feature = "ui-production")]
    pub approval_scout_model: Option<String>,
    #[cfg(feature = "ui-production")]
    pub approval_scout_reasoning_effort: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub avatar_path: Option<String>,
    #[serde(default)]
    pub avatar_source_path: Option<String>,
    #[serde(default)]
    pub avatar_transform: Option<AvatarTransform>,
}

/// PUT only the avatar fields (tri-state server-side; all three always sent,
/// so `None` = JSON null = clear). Keep `update_agent` avatar-free — its
/// config saves must never touch these.
pub async fn update_agent_avatar(
    id: &str,
    avatar_path: Option<&str>,
    avatar_source_path: Option<&str>,
    transform: Option<&AvatarTransform>,
) -> Result<AgentResponse, String> {
    let body = serde_json::json!({
        "avatar_path": avatar_path,
        "avatar_source_path": avatar_source_path,
        "avatar_transform": transform,
    });
    api_call(
        put(&format!("{BASE_URL}/agents/{id}")),
        Some(&body),
        "update_agent_avatar",
        false,
    )
    .await
}

/// A terminated agent from `GET /agents?status=terminated`; only fields the
/// restore UI needs.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TerminatedAgent {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub role: Option<String>,
    /// Set on ephemeral forks; panel filters these out (`not_revivable`).
    #[serde(default)]
    pub ephemeral_parent_id: Option<String>,
}

/// Lists all terminated agents (persistent + ephemeral); client filters to
/// persistent before rendering restore affordances.
pub async fn fetch_terminated_agents() -> Result<Vec<TerminatedAgent>, String> {
    api_call(
        get(&format!("{BASE_URL}/agents?status=terminated")),
        None,
        "fetch_terminated_agents",
        false,
    )
    .await
}

/// Bring a terminated persistent agent back to idle. Verbose so a 409
/// `name_collision` (name reclaimed by a live agent) reaches the caller.
pub async fn restore_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/restore")),
        None,
        "restore_agent",
        true,
    )
    .await
}

/// User-facing message for a restore failure; shared by every restore caller.
pub fn restore_error_message(e: &str) -> String {
    if e.contains("name_collision") {
        "Can't restore — a live agent now has that name. Rename it first.".to_string()
    } else if e.contains("agent_cap_reached") {
        "Agent cap reached — terminate an agent to make room.".to_string()
    } else {
        format!("Restore failed: {e}")
    }
}

/// Verbose so a 409 `already_terminated` (raced termination) is
/// distinguishable from real failures.
pub async fn terminate_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/terminate")),
        None,
        "terminate_agent",
        true,
    )
    .await
}

/// Clear an agent's `errored` state so the dispatcher re-picks it up. The
/// message that tripped the error stays queued and re-runs next tick; caller
/// must delete it first if the message itself is the problem.
pub async fn retry_agent(agent_id: &str) -> Result<(), String> {
    api_call_unit(
        post(&format!("{BASE_URL}/agents/{agent_id}/retry")),
        None,
        "retry_agent",
        false,
    )
    .await
}

/// Response for `POST /agents/{id}/stop`; `was_executing` predicts an
/// `agent.interrupted` follow-up, `obligations_failed` is the cascade count.
#[derive(Debug, Deserialize)]
pub struct StopAgentResponse {
    #[allow(dead_code)]
    pub stopped: bool,
    pub was_executing: bool,
    pub obligations_failed: u32,
}

/// Halt an agent's current turn without terminating; idempotent when idle
/// (`was_executing: false`); 409 if already terminated.
pub async fn stop_agent(agent_id: &str) -> Result<StopAgentResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/{agent_id}/stop")),
        None,
        "stop_agent",
        false,
    )
    .await
}

/// `POST /agents/stop-all` response: stops every non-terminated agent;
/// per-agent errors are logged but don't fail the call.
#[derive(Debug, Deserialize)]
pub struct StopAllResponse {
    pub stopped: u32,
    pub obligations_failed_total: u32,
}

pub async fn stop_all() -> Result<StopAllResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/stop-all")),
        None,
        "stop_all",
        false,
    )
    .await
}

/// `POST /agents/clear-all` response: two-pass drain (pass 1 fails outbound
/// callbacks incl. `ask_user`, pass 2 drains inboxes); inbound cascade is
/// de-duped against pass-1 failures.
#[derive(Debug, Deserialize)]
pub struct ClearAllResponse {
    pub agents_cleared: u32,
    pub messages_deleted_total: u32,
    pub outbound_callbacks_failed: u32,
    pub awaiting_user_callbacks_failed: u32,
    pub inbound_callbacks_failed: u32,
    pub auto_terminated_forks: u32,
}

/// Canvas-wide drain; pairs with `pause_dispatcher` for the panic button.
/// Per-row updates flow via `message.deleted{reason:"cleared"}` SSE — this
/// call's body is just aggregate counters for the toast.
pub async fn clear_all() -> Result<ClearAllResponse, String> {
    api_call(
        post(&format!("{BASE_URL}/agents/clear-all")),
        None,
        "clear_all",
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hydrated_save_sends_null_to_clear_and_values_to_set() {
        let body = update_agent_body(
            Some("t"),
            None,
            Some(None),
            Some(Some("high")),
            Scouts {
                skill: ScoutConfig {
                    model: Some(None),
                    effort: Some(Some("low")),
                },
                ..Default::default()
            },
        );
        // contains_key first: indexing a missing key also yields Null, which
        // would let an omit-on-clear regression pass silently.
        let obj = body.as_object().unwrap();
        assert!(obj.contains_key("model"));
        assert!(obj["model"].is_null());
        assert!(obj.contains_key("skill_scout_model"));
        assert!(obj["skill_scout_model"].is_null());
        assert_eq!(obj["reasoning_effort"], "high");
        assert_eq!(obj["skill_scout_reasoning_effort"], "low");
    }

    proptest::proptest! {
        #[test]
        fn scout_updates_distinguish_omitted_cleared_and_set_fields(
            changes in proptest::array::uniform6(0..=2u8),
        ) {
            let values = [None, Some(None), Some(Some("pin"))];
            let mut changes = changes.into_iter().map(|i| values[i as usize]);
            let scouts = Scouts::from_fn(|_| ScoutConfig {
                model: changes.next().unwrap(), effort: changes.next().unwrap(),
            });
            let body = update_agent_body(None, None, None, None, scouts.clone());
            for (key, expected) in [
                ("skill_scout_model", scouts.skill.model),
                ("skill_scout_reasoning_effort", scouts.skill.effort),
                ("tool_scout_model", scouts.tool.model),
                ("tool_scout_reasoning_effort", scouts.tool.effort),
                ("approval_scout_model", scouts.approval.model),
                ("approval_scout_reasoning_effort", scouts.approval.effort),
            ] {
                proptest::prop_assert_eq!(body.get(key).cloned(), expected.map(|v| serde_json::json!(v)));
            }
        }
    }

    #[test]
    fn scout_effort_clear_sends_null() {
        let body = update_agent_body(
            None,
            None,
            None,
            None,
            Scouts {
                skill: ScoutConfig {
                    model: None,
                    effort: Some(None),
                },
                ..Default::default()
            },
        );
        let obj = body.as_object().unwrap();
        assert!(obj.contains_key("skill_scout_reasoning_effort"));
        assert!(obj["skill_scout_reasoning_effort"].is_null());
    }

    #[test]
    fn unhydrated_save_omits_model_fields_entirely() {
        let body = update_agent_body(Some("renamed"), None, None, None, Default::default());
        let obj = body.as_object().unwrap();
        assert!(!obj.contains_key("model"));
        assert!(!obj.contains_key("reasoning_effort"));
        assert!(!obj.contains_key("skill_scout_model"));
        assert!(!obj.contains_key("skill_scout_reasoning_effort"));
        assert_eq!(body["title"], "renamed");
    }

    #[test]
    fn duplicate_errors_map_every_server_code_to_friendly_text() {
        // Verbose errors embed the response body, so codes appear as substrings.
        for (code, expect) in [
            ("name_collision", "no free name"),
            ("agent_cap_reached", "Agent cap reached"),
            ("duplicate_source_terminated", "restore it first"),
            (
                "duplicate_source_is_ephemeral_fork",
                "Continue Conversation",
            ),
            ("duplicate_source_not_found", "no longer exists"),
        ] {
            let msg = duplicate_error_message(&format!("400: {{\"code\":\"{code}\"}}"));
            assert!(msg.contains(expect), "{code} -> {msg}");
            assert!(!msg.contains("{"), "no raw JSON in the toast: {msg}");
        }
        // Unknown errors keep the raw detail for debugging.
        assert!(duplicate_error_message("boom").contains("boom"));
    }

    #[test]
    fn create_errors_separate_definite_rejections_from_ambiguous_failures() {
        let cap = create_error_message(
            r#"create_agent returned 429: {"error":"Agent cap reached (10 persistent agents)","code":"agent_cap_reached"}"#,
        );
        assert_eq!(
            cap,
            "Agent limit reached — terminate agents or raise the cap. Draft kept."
        );
        let collision = create_error_message(
            r#"create_agent returned 409: {"error":"An agent named 'Ada' already exists.","code":"name_collision"}"#,
        );
        assert_eq!(
            collision,
            "Agent not created: An agent named 'Ada' already exists. Draft kept."
        );
        assert_eq!(
            create_error_message(r#"create_agent returned 400: {"code":"invalid_model_tier"}"#),
            "Agent not created: invalid_model_tier. Draft kept."
        );
        assert_eq!(
            create_error_message("create_agent returned 403: <html>forbidden</html>"),
            "Agent not created (HTTP 403). Draft kept."
        );
        for ambiguous in [
            "create_agent request failed: NetworkError",
            "create_agent returned 500: {\"error\":\"db\",\"code\":\"internal\"}",
            "create_agent returned 502: ",
            "create_agent returned 408: {\"error\":\"timeout\"}",
            "create_agent parse failed: missing field `id`",
        ] {
            assert!(
                create_error_message(ambiguous).starts_with("Could not confirm"),
                "{ambiguous}"
            );
        }
    }

    #[test]
    fn revert_errors_map_every_server_code_to_friendly_text() {
        for (code, expect) in [
            ("revert_timeout", "try again in a moment"),
            ("revert_target_terminated", "restore it first"),
            ("revert_target_is_ephemeral_fork", "can't be reset"),
            ("revert_target_not_found", "no longer exists"),
            ("invalid_from_seq", "can't anchor"),
            ("revert_anchor_changed", "refresh and try again"),
        ] {
            let msg = revert_error_message(&format!("409: {{\"code\":\"{code}\"}}"));
            assert!(msg.contains(expect), "{code} -> {msg}");
            assert!(!msg.contains("{"), "no raw JSON in the toast: {msg}");
        }
        assert!(revert_error_message("boom").contains("boom"));
    }
}

#[cfg(all(test, feature = "ui-production"))]
mod canonical_title_tests {
    use super::*;

    #[test]
    fn canonical_title_is_read_without_inventing_absent_echo() {
        let mut wire = serde_json::json!({"id":"atlas","status":"idle","system_prompt":null});
        let absent: AgentResponse = serde_json::from_value(wire.clone()).unwrap();
        assert!(absent.title.is_none());
        wire["title"] = serde_json::json!("Canonical renamed Atlas");
        let present: AgentResponse = serde_json::from_value(wire).unwrap();
        assert_eq!(present.title.as_deref(), Some("Canonical renamed Atlas"));
    }
}

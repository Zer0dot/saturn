use saturn_app_client::surfaces::loadout::{Scout, ScoutConfig, Scouts};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{get, post, put};
use crate::models::AgentNode;

/// Create a new agent via POST /agents. Returns the server-assigned agent.
/// `model: None` omits the field (tier default); `Some` sends an override;
/// `model_tier` binds a symbolic tier instead of a pin.
pub async fn create_agent(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
) -> Result<AgentResponse, String> {
    let body = create_agent_body(title, system_prompt, model, model_tier, reasoning_effort);
    // Verbose: `create_error_message` reads the rejection body.
    post("agents")
        .body(body)
        .verbose()
        .json("create_agent")
        .await
}

pub fn create_agent_body(
    title: &str,
    system_prompt: Option<&str>,
    model: Option<&str>,
    model_tier: Option<&str>,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    let mut body = json!({ "title": title });
    for (key, value) in [
        ("system_prompt", system_prompt),
        ("model", model),
        ("model_tier", model_tier),
        ("reasoning_effort", reasoning_effort),
    ] {
        if let Some(value) = value {
            body[key] = json!(value);
        }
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
        body["model_tier"] = json!(tier);
    }
    put(format!("agents/{id}"))
        .body(body)
        .verbose()
        .json("update_agent")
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
    let mut body = json!({});
    for (key, value) in [
        ("title", title.map(Some)),
        ("system_prompt", system_prompt.map(Some)),
        ("model", model),
        ("reasoning_effort", reasoning_effort),
    ] {
        if let Some(value) = value {
            body[key] = json!(value);
        }
    }
    for kind in Scout::ALL {
        let scout = &scouts[kind];
        if let Some(model) = scout.model {
            body[format!("{}_scout_model", kind.slug())] = json!(model);
        }
        if let Some(effort) = scout.effort {
            body[format!("{}_scout_reasoning_effort", kind.slug())] = json!(effort);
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
    let mut body = json!({});
    if let Some(t) = title {
        body["title"] = json!(t);
    }
    post(format!("agents/{fork_id}/continue"))
        .body(body)
        .verbose()
        .json("continue_conversation")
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
    let mut body = json!({});
    if let Some(t) = title {
        body["title"] = json!(t);
    }
    if let Some(s) = up_to_seq {
        body["up_to_seq"] = json!(s);
    }
    post(format!("agents/{agent_id}/duplicate"))
        .body(body)
        .verbose()
        .json("duplicate_agent")
        .await
}

/// Sender-owned rewind; ordinary human messages only. Never automatically resends.
#[cfg(feature = "ui-production")]
pub async fn rewind_owned_message(agent_id: &str, message_id: &str) -> Result<(), String> {
    post(format!("agents/{agent_id}/history/{message_id}/rewind"))
        .verbose()
        .unit("rewind_owned_message")
        .await
}

/// Administrative legacy reset; stops the turn, drains the queue, and deletes from `from_seq`.
pub async fn revert_agent(agent_id: &str, from_seq: i64) -> Result<(), String> {
    post(format!("agents/{agent_id}/revert"))
        .body(json!({ "from_seq": from_seq }))
        .verbose()
        .unit("revert_agent")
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

/// User-facing message for a `create_agent` failure. Only a definite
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
    pub title: Option<String>,
    /// Spawn lineage; used to re-link a restored off-canvas node's spawn edge.
    pub parent_id: Option<String>,
    pub system_prompt: Option<String>,
    pub model: Option<String>,
    pub model_tier: Option<String>,
    pub reasoning_effort: Option<String>,
    pub skill_scout_model: Option<String>,
    pub skill_scout_reasoning_effort: Option<String>,
    #[cfg(feature = "ui-production")]
    pub tool_scout_model: Option<String>,
    #[cfg(feature = "ui-production")]
    pub tool_scout_reasoning_effort: Option<String>,
    #[cfg(feature = "ui-production")]
    pub approval_scout_model: Option<String>,
    #[cfg(feature = "ui-production")]
    pub approval_scout_reasoning_effort: Option<String>,
    pub avatar_source_path: Option<String>,
    pub avatar_transform: Option<AvatarTransform>,
}

impl AgentNode {
    /// Hydrates the configuration this agent's `GET`/`POST` answered with.
    pub fn load_config(&mut self, config: AgentResponse) {
        self.prompt_addendum = config.system_prompt;
        self.model = config.model;
        self.model_tier = config.model_tier;
        self.model_binding_edited = false;
        self.reasoning_effort = config.reasoning_effort;
        self.skill_scout_model = config.skill_scout_model;
        self.skill_scout_reasoning_effort = config.skill_scout_reasoning_effort;
        self.config_loaded = true;
    }

    /// The node for an agent this client just created, titled as the server has it.
    #[cfg(feature = "ui-production")]
    pub fn created(mut response: AgentResponse, title: String) -> Self {
        let title = response.title.take().unwrap_or(title);
        let mut node = Self::new(response.id.clone(), title, None, None, None);
        node.load_config(response);
        node
    }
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
    let body = json!({
        "avatar_path": avatar_path,
        "avatar_source_path": avatar_source_path,
        "avatar_transform": transform,
    });
    put(format!("agents/{id}"))
        .body(body)
        .json("update_agent_avatar")
        .await
}

/// A terminated agent from `GET /agents?status=terminated`; only fields the
/// restore UI needs.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TerminatedAgent {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
    /// Set on ephemeral forks; panel filters these out (`not_revivable`).
    pub ephemeral_parent_id: Option<String>,
}

/// Lists all terminated agents (persistent + ephemeral); client filters to
/// persistent before rendering restore affordances.
pub async fn fetch_terminated_agents() -> Result<Vec<TerminatedAgent>, String> {
    get("agents?status=terminated")
        .json("fetch_terminated_agents")
        .await
}

/// The signed-in user's agents by last send, newest first.
pub async fn fetch_recent_sends(limit: u32) -> Result<Vec<String>, String> {
    #[derive(Deserialize)]
    struct Row {
        agent_id: String,
    }
    let rows: Result<Vec<Row>, String> = get(format!("me/recent?limit={limit}"))
        .json("fetch_recent_sends")
        .await;
    Ok(rows?.into_iter().map(|row| row.agent_id).collect())
}

/// Bring a terminated persistent agent back to idle. Verbose so a 409
/// `name_collision` (name reclaimed by a live agent) reaches the caller.
pub async fn restore_agent(agent_id: &str) -> Result<(), String> {
    post(format!("agents/{agent_id}/restore"))
        .verbose()
        .unit("restore_agent")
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
    post(format!("agents/{agent_id}/terminate"))
        .verbose()
        .unit("terminate_agent")
        .await
}

/// Clear an agent's `errored` state so the dispatcher re-picks it up. The
/// message that tripped the error stays queued and re-runs next tick; caller
/// must delete it first if the message itself is the problem.
pub async fn retry_agent(agent_id: &str) -> Result<(), String> {
    post(format!("agents/{agent_id}/retry"))
        .unit("retry_agent")
        .await
}

/// Response for `POST /agents/{id}/stop`; `was_executing` predicts an
/// `agent.interrupted` follow-up, `obligations_failed` is the cascade count.
#[derive(Debug, Deserialize)]
pub struct StopAgentResponse {
    pub was_executing: bool,
    pub obligations_failed: u32,
}

/// Halt an agent's current turn without terminating; idempotent when idle
/// (`was_executing: false`); 409 if already terminated.
pub async fn stop_agent(agent_id: &str) -> Result<StopAgentResponse, String> {
    post(format!("agents/{agent_id}/stop"))
        .json("stop_agent")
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
    post("agents/stop-all").json("stop_all").await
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
    post("agents/clear-all").json("clear_all").await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_body_maps_each_slot_to_its_own_key_and_omits_none() {
        let body = create_agent_body("t", Some("p"), Some("m"), Some("tier"), Some("e"));
        assert_eq!(
            body,
            json!({"title": "t", "system_prompt": "p", "model": "m",
                "model_tier": "tier", "reasoning_effort": "e"})
        );
        assert_eq!(
            create_agent_body("t", None, None, None, None),
            json!({"title": "t"})
        );
    }

    fn configured(title: Option<&str>) -> AgentResponse {
        serde_json::from_value(json!({
            "id": "a", "title": title, "system_prompt": "prompt", "model": "model",
            "model_tier": "tier", "reasoning_effort": "effort",
            "skill_scout_model": "scout", "skill_scout_reasoning_effort": "scout-effort",
        }))
        .unwrap()
    }

    #[test]
    fn load_config_fills_each_node_field_from_its_own_response_field() {
        let mut node = AgentNode {
            model_binding_edited: true,
            ..Default::default()
        };
        node.load_config(configured(None));
        let loaded = [
            &node.prompt_addendum,
            &node.model,
            &node.model_tier,
            &node.reasoning_effort,
            &node.skill_scout_model,
            &node.skill_scout_reasoning_effort,
        ];
        let expected = ["prompt", "model", "tier", "effort", "scout", "scout-effort"];
        assert_eq!(loaded.map(|field| field.as_deref()), expected.map(Some));
        assert!(node.config_loaded && !node.model_binding_edited);
    }

    #[cfg(feature = "ui-production")]
    #[test]
    fn a_created_node_takes_the_server_title_else_the_requested_one() {
        for (server, expected) in [(Some("Atlas (2)"), "Atlas (2)"), (None, "Atlas")] {
            let node = AgentNode::created(configured(server), "Atlas".into());
            assert_eq!((node.id.as_str(), node.title.as_str()), ("a", expected));
            assert!(node.config_loaded);
            assert_eq!(node.model.as_deref(), Some("model"));
        }
    }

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
    fn duplicate_and_revert_errors_map_every_server_code_to_friendly_text() {
        let duplicate: fn(&str) -> String = duplicate_error_message;
        let revert: fn(&str) -> String = revert_error_message;
        // Verbose errors embed the response body, so codes appear as substrings.
        for (map, code, expect) in [
            (duplicate, "name_collision", "no free name"),
            (duplicate, "agent_cap_reached", "Agent cap reached"),
            (duplicate, "duplicate_source_terminated", "restore it first"),
            (
                duplicate,
                "duplicate_source_is_ephemeral_fork",
                "Continue Conversation",
            ),
            (duplicate, "duplicate_source_not_found", "no longer exists"),
            (revert, "revert_timeout", "try again in a moment"),
            (revert, "revert_target_terminated", "restore it first"),
            (revert, "revert_target_is_ephemeral_fork", "can't be reset"),
            (revert, "revert_target_not_found", "no longer exists"),
            (revert, "invalid_from_seq", "can't anchor"),
            (revert, "revert_anchor_changed", "refresh and try again"),
        ] {
            let msg = map(&format!("409: {{\"code\":\"{code}\"}}"));
            assert!(msg.contains(expect), "{code} -> {msg}");
            assert!(!msg.contains("{"), "no raw JSON in the toast: {msg}");
        }
        // Unknown errors keep the raw detail for debugging.
        for map in [duplicate, revert] {
            assert!(map("boom").contains("boom"));
        }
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

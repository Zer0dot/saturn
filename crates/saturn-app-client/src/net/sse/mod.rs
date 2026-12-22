use std::{collections::HashMap, rc::Rc};

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::*;
use crate::net::{api::BASE_URL, github_grant::GithubGrantStatus};

// Same-title prompt updates must invalidate a clean, open Loadout too.
static AGENT_CONFIGURATION_REVISIONS: GlobalSignal<HashMap<String, u64>> =
    Signal::global(HashMap::new);

#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
pub(crate) fn agent_configuration_revision(id: &str) -> u64 {
    AGENT_CONFIGURATION_REVISIONS
        .read()
        .get(id)
        .copied()
        .unwrap_or_default()
}

mod agent_lifecycle;
mod callbacks;
mod history_stream;
mod integrations;
mod messages;
mod misc;
mod workstream;

use agent_lifecycle::*;
pub(crate) use callbacks::refresh_pending_questions;
use callbacks::{
    handle_ask_user, handle_callback_cleanup, handle_callback_created, handle_user_callback_failed,
    handle_user_callback_fulfilled,
};
use history_stream::*;
use integrations::*;
use messages::*;
use misc::*;
use workstream::*;

const BASE_DELAY_MS: u32 = 1_000;
const MAX_BACKOFF_MS: u32 = 30_000;

/// Declares the handler signals once: the struct, its lookup, and test providers.
macro_rules! sse_signals {
    ($($(#[$doc:meta])* $field:ident: $state:ty,)*) => {
        /// All context signals needed by SSE event handlers.
        #[derive(Clone, Copy)]
        pub struct SseSignals {
            $($(#[$doc])* pub $field: Signal<$state>,)*
            pub github_can_grant: GithubGrantStatus,
        }

        impl SseSignals {
            /// Gathers every handler signal from the providers installed by `App`.
            pub fn from_context() -> Self {
                Self {
                    $($field: use_context(),)*
                    github_can_grant: use_context(),
                }
            }

            #[cfg(test)]
            fn provide_defaults() -> Self {
                $(use_context_provider(|| Signal::new(<$state>::default()));)*
                let user = use_context();
                use_context_provider(|| GithubGrantStatus::new(user));
                Self::from_context()
            }
        }
    };
}

sse_signals! {
    graph: GraphState,
    positions: NodePositions,
    sim: SimState,
    conn: ConnectionState,
    dispatcher: DispatcherState,
    ui: UiState,
    particles: ParticleState,
    history_stream: HistoryStreamState,
    inbox_stream: InboxStreamState,
    streaming: StreamingState,
    ask_user: AskUserState,
    asked_edges: AskedEdgesState,
    asked_questions: AskedQuestionsState,
    files: FilesState,
    github_auth: GithubAuthState,
    github_pat: GithubPatState,
    toasts: ToastState,
    users: UsersState,
    current_user: CurrentUserState,
    integrations: IntegrationsState,
    provider_keys: ProviderKeysState,
    tier_models: TierModelsState,
    models_registry: ModelsState,
    /// Self-host Codex sign-in status; `None` until loaded or on hosted builds.
    codex_status: Option<CodexStatus>,
    codex_status_revision: CodexStatusRequestRevision,
    model_context: ModelContextState,
    web_search: WebSearchState,
    presence: PresenceState,
    ws_socket: Option<web_sys::WebSocket>,
    drafts: DraftsState,
    host_grants_rev: HostGrantsRevision,
    skill_loadout_rev: SkillLoadoutRevision,
    tool_approval_rev: ToolApprovalRevision,
    /// Production rail: canvas wait graph and the user's send-ordered Recent.
    work: WorkState,
    recent_sends: RecentSendsState,
}

impl SseSignals {
    /// The slice of signals the shared node-removal path touches.
    pub(super) fn removal(&self) -> crate::helpers::removal::RemovalCtx {
        crate::helpers::removal::RemovalCtx {
            graph: self.graph,
            positions: self.positions,
            particles: self.particles,
            sim: self.sim,
            ui: self.ui,
            drafts: self.drafts,
        }
    }
}

const EVENT_NAMES: &[&str] = &[
    "agent.spawned",
    "agent.terminated",
    "agent.restored",
    "agent.workstream_entered",
    "agent.workstream_exited",
    "message.sent",
    "message.processed",
    "message.deleted",
    "callback.created",
    "callback.fulfilled",
    "callback.failed",
    "agent.ask_user",
    "agent.ask_agent",
    "user.ask_agent",
    "user.callback_fulfilled",
    "user.callback_failed",
    "agent.status_changed",
    "agent.updated",
    "agent.errored",
    "agent.provider_error",
    "agent.history_updated",
    "workstream.dissolved",
    "agent.compaction_started",
    "agent.compaction_completed",
    "agent.compaction_failed",
    "agent.history_reverted",
    "agent.interrupted",
    "agent.stopped",
    // agents.stopped_all / inboxes_cleared aren't registered: per-agent
    // agent.stopped + message.deleted{reason:cleared} drive node visuals;
    // aggregates are toast-only (toolbar reads the HTTP response directly).
    "agent.stream_chunk",
    "agent.reasoning_chunk",
    "agent.stream_end",
    "github.connected",
    "github.disconnected",
    "github.app_provisioned",
    "github.app_deprovisioned",
    "github.pat_updated",
    "github.pat_cleared",
    "github.auth_mode_changed",
    "integration.created",
    "integration.updated",
    "integration.detached",
    "integration.deleted",
    "integration.test_failed",
    "integration.authorization_required",
    "trigger.fired",
    "dispatcher.paused",
    "dispatcher.resumed",
    "provider_key.updated",
    "settings.tier_models_updated",
    "settings.default_tier_updated",
    "settings.reasoning_effort_updated",
    "settings.model_context_updated",
    "models.updated",
    "codex.auth_invalidated",
    "host_grant.granted",
    "host_grant.revoked",
    "web_search.updated",
    "tool.blocked",
    "skill.invoked",
    "skill.created",
    "skill.updated",
    "skill.deleted",
    "skill.attached",
    "skill.detached",
];

fn disconnect(mut ctx: SseSignals) {
    ctx.conn.write().sse_connected = false;
    ctx.history_stream.write().set_connected(false);
    ctx.streaming.set(StreamingState::default());
}

pub fn change_viewer(mut ctx: SseSignals, viewer: Option<&str>) {
    {
        let mut conn = ctx.conn.write();
        if let Some(source) = conn.source.take() {
            source.set_onerror(None);
            source.set_onopen(None);
            source.close();
        }
        *conn = ConnectionState {
            generation: conn.generation + 1,
            ..Default::default()
        };
    }
    disconnect(ctx);
    ctx.history_stream.write().sync_user(viewer);
    ctx.inbox_stream.set(InboxStreamState::default());
    ctx.files.set(FilesState::default());
    if viewer.is_some() {
        connect_sse(ctx);
    }
}

/// Connect to the SSE event stream and dispatch events to state signals.
fn connect_sse(ctx: SseSignals) {
    let mut history_stream = ctx.history_stream;
    let mut conn = ctx.conn;
    let url = format!("{BASE_URL}/events");
    let init = web_sys::EventSourceInit::new();
    init.set_with_credentials(true);
    let es = match web_sys::EventSource::new_with_event_source_init_dict(&url, &init) {
        Ok(es) => es,
        Err(_) => {
            disconnect(ctx);
            schedule_reconnect(ctx);
            return;
        }
    };

    let generation = conn.peek().generation;
    conn.write().source = Some(es.clone());
    let es_rc = Rc::new(es);

    let mut dispatcher_bootstrap = ctx.dispatcher;
    let ui_open = ctx.ui;
    let mut asked_reconnect = ctx.asked_questions;
    let mut graph_reconnect = ctx.graph;
    let graph_pending = ctx.graph;
    let ask_user_reconnect = ctx.ask_user;
    let current_user_reconnect = ctx.current_user;
    let codex_reconnect = ctx.codex_status;
    let codex_revision_reconnect = ctx.codex_status_revision;
    let mut work_reconnect = ctx.work;
    let mut recent_reconnect = ctx.recent_sends;
    let on_open = Closure::<dyn FnMut()>::new(move || {
        if conn.peek().generation != generation {
            return;
        }
        history_stream.write().set_connected(true);
        let mut c = conn.write();
        c.sse_connected = true;
        c.reconnect_attempts = 0;
        c.reconnecting = false;
        drop(c);
        clear_all_compacting(&mut graph_reconnect.write());
        // Waits and sends that happened while disconnected aren't replayed.
        work_reconnect.write().invalidate();
        recent_reconnect.write().invalidate();
        // The invalidation event is not replayed. If it landed while SSE was
        // disconnected, this authoritative status read closes a mounted
        // Settings view before its next Refresh click.
        refetch_codex_status(codex_reconnect, codex_revision_reconnect);

        // Dispatcher pause is in-memory-only Saturn-side and can flip during a
        // disconnect; refetch on every (re)connect instead of trusting stale SSE.
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(status) = crate::net::api::fetch_dispatcher_status().await {
                if let Ok(mut d) = dispatcher_bootstrap.try_write() {
                    d.paused = status.paused;
                    d.paused_since = status.paused_since;
                }
            }
        });
        // Pending asks are user-scoped and forward-only on SSE, so reconnect
        // reconciles the REST snapshot while preserving events racing the read.
        wasm_bindgen_futures::spawn_local(async move {
            let _ = refresh_pending_questions(
                ask_user_reconnect,
                graph_pending,
                current_user_reconnect,
                ctx.github_can_grant,
            )
            .await;
        });
        // Backfills the open agent's Asked tab: asks (created/resolved) during the
        // disconnect window missed SSE; merge_refresh dedups, preserves scroll pos.
        if let Some(id) = ui_open.read().selected_node.clone() {
            if !id.is_empty() && !id.starts_with("local-") {
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok(rows) =
                        crate::net::api::fetch_asked_questions(&id, ASKED_PAGE_SIZE as u32, 0).await
                    {
                        let fetched: Vec<AskedQuestion> =
                            rows.into_iter().map(Into::into).collect();
                        if let Ok(mut a) = asked_reconnect.try_write() {
                            a.merge_refresh(id, fetched);
                        }
                    }
                });
            }
        }
    });
    es_rc.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    let _ = on_open.into_js_value();

    let es_for_error = es_rc.clone();
    let on_error = Closure::<dyn FnMut()>::new(move || {
        if conn.peek().generation != generation {
            return;
        }
        let ready_state = es_for_error.ready_state();
        disconnect(ctx);
        if ready_state == 2 {
            es_for_error.close();
            schedule_reconnect(ctx);
        }
    });
    es_rc.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    let _ = on_error.into_js_value();

    // One listener per event; parses once, forwards to central dispatch.
    for name in EVENT_NAMES {
        register_event(&es_rc, name, ctx);
    }
}

fn register_event(es: &web_sys::EventSource, event_name: &str, ctx: SseSignals) {
    let generation = ctx.conn.peek().generation;
    let name_owned = event_name.to_string();
    let closure =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |evt: web_sys::MessageEvent| {
            if ctx.conn.peek().generation != generation {
                return;
            }
            crate::render_health::desktop::event();
            if let Some(data) = evt.data().as_string() {
                dispatch_data(&name_owned, &data, ctx);
                let mut conn = ctx.conn;
                update_timestamp(&mut conn);
            }
        });
    es.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref())
        .unwrap();
    let _ = closure.into_js_value();
}

fn dispatch_data(name: &str, data: &str, mut ctx: SseSignals) {
    // Parse from the original UTF-8, never through a JS Number.
    match serde_json::from_str::<SseEvent>(data) {
        Ok(event) => dispatch(event, ctx),
        Err(_) => {
            if matches!(
                name,
                "agent.history_updated"
                    | "agent.history_reverted"
                    | "agent.compaction_completed"
                    | "message.sent"
                    | "message.processed"
                    | "message.deleted"
            ) {
                ctx.history_stream.write().decode_revision += 1;
            }
            crate::trace_warn!("[SSE parse error] event={}", name);
        }
    }
}

fn dispatch(event: SseEvent, ctx: SseSignals) {
    match event {
        SseEvent::AgentSpawned {
            id,
            parent_id,
            title,
            role,
            ephemeral_parent_id,
            avatar_path,
        } => handle_agent_spawned(
            ctx,
            id,
            parent_id,
            title,
            role,
            ephemeral_parent_id,
            avatar_path,
        ),
        SseEvent::AgentTerminated { id, reason } => {
            work_drop_agent(ctx, &id);
            handle_agent_terminated(ctx, id, reason)
        }
        SseEvent::AgentRestored {
            id,
            title,
            role,
            avatar_path,
        } => handle_agent_restored(ctx, id, title, role, avatar_path),
        SseEvent::AgentWorkstreamEntered { id, workstream } => {
            handle_workstream_changed(ctx, id, Some(workstream))
        }
        SseEvent::AgentWorkstreamExited { id, .. } => handle_workstream_changed(ctx, id, None),
        SseEvent::MessageSent {
            id,
            sender,
            to,
            msg_type,
            urgency,
            payload,
            created_at,
            workstream: _,
            attachments,
        } => {
            if sender.kind == "user" && msg_type == "standard" {
                if let Some(user_id) = sender.id.as_deref() {
                    ctx.recent_sends.clone().write().record_send(user_id, &to);
                }
            }
            handle_message_sent(
                ctx,
                id,
                sender,
                to,
                msg_type,
                urgency,
                payload,
                created_at,
                attachments,
            )
        }
        SseEvent::MessageProcessed { id, agent_id } => handle_message_processed(ctx, id, agent_id),
        SseEvent::MessageDeleted { id, agent_id, .. } => handle_message_deleted(ctx, id, agent_id),
        SseEvent::CallbackCreated { id, from, to } => {
            // Endpoints may be forks; `/work` normalizes them to parents.
            ctx.work.clone().write().invalidate();
            handle_callback_created(ctx, id, from, to)
        }
        SseEvent::CallbackFulfilled {
            id,
            response,
            options,
        } => {
            ctx.work.clone().write().graph.remove_callback(&id);
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.remove(&id);
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &id,
                AskedQuestionStatus::Resolved {
                    response,
                    options,
                    at: now,
                },
            );
            handle_callback_cleanup(ctx, id);
        }
        SseEvent::CallbackFailed { id, reason } => {
            ctx.work.clone().write().graph.remove_callback(&id);
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.remove(&id);
            let now = js_sys::Date::now();
            ctx.asked_questions
                .clone()
                .write()
                .update_status(&id, AskedQuestionStatus::Failed { reason, at: now });
            handle_callback_cleanup(ctx, id);
        }
        SseEvent::AgentHistoryUpdated { agent_id, entry } => {
            handle_history_updated(ctx, agent_id, entry)
        }
        SseEvent::AgentUpdated { id, title } => handle_agent_updated(ctx, id, title),
        SseEvent::AgentStatusChanged { id, status } => {
            if status == "terminated" {
                work_drop_agent(ctx, &id);
            }
            handle_status_changed(ctx, id, status)
        }
        SseEvent::AgentErrored { id, error_message } => {
            handle_agent_errored(ctx, id, error_message)
        }
        SseEvent::AgentProviderError {
            id,
            detail,
            retrying,
        } => handle_provider_error(ctx, id, detail, retrying),
        SseEvent::WorkstreamDissolved { .. } => {}
        SseEvent::AgentCompactionStarted {
            agent_id,
            token_count,
        } => handle_compaction_started(ctx, agent_id, token_count),
        SseEvent::AgentCompactionCompleted {
            agent_id,
            summary_len,
        } => handle_compaction_completed(ctx, agent_id, summary_len),
        SseEvent::AgentCompactionFailed { agent_id, reason } => {
            handle_compaction_failed(ctx, agent_id, reason)
        }
        SseEvent::AgentHistoryReverted { agent_id } => handle_history_reverted(ctx, agent_id),
        SseEvent::AgentStreamChunk { agent_id, content } => {
            handle_stream_chunk(ctx, agent_id, content)
        }
        SseEvent::AgentReasoningChunk { agent_id, content } => {
            handle_reasoning_chunk(ctx, agent_id, content)
        }
        SseEvent::AgentStreamEnd { agent_id } => handle_stream_end(ctx, agent_id),
        SseEvent::AgentInterrupted { id } => handle_agent_interrupted(ctx, id),
        SseEvent::AgentStopped { id, was_executing } => {
            handle_agent_stopped(ctx, id, was_executing)
        }
        SseEvent::AgentAskUser {
            agent_id,
            agent_title,
            callback_id,
            question,
            options,
            sub_questions,
            target_user,
            purpose,
        } => handle_ask_user(
            ctx,
            agent_id,
            agent_title,
            callback_id,
            question,
            options,
            sub_questions,
            target_user,
            purpose,
        ),
        SseEvent::AgentAskAgent {
            exchange_id,
            asker_id,
            target_id,
            fork_id,
            callback_id,
            question,
            options,
        } => {
            ctx.work.clone().write().invalidate();
            let mut asked = ctx.asked_edges;
            asked.write().by_callback.insert(
                callback_id.clone(),
                AskedEdge {
                    asker_id: asker_id.clone(),
                    target_id: target_id.clone(),
                },
            );
            ctx.asked_questions.clone().write().push(
                target_id,
                AskedQuestion {
                    skill_name: None,
                    callback_id,
                    exchange_id,
                    asker: Asker::Agent(asker_id),
                    fork_id,
                    question,
                    options,
                    asked_at: js_sys::Date::now(),
                    status: AskedQuestionStatus::Pending,
                },
            );
        }
        // No asked-edge for user-asker (no user node to anchor to) — the orbiting
        // fork conveys activity; provenance + Q&A live in the Asked tab.
        SseEvent::UserAskAgent {
            exchange_id,
            user_id,
            target_id,
            fork_id,
            callback_id,
            question,
            options,
        } => {
            ctx.asked_questions.clone().write().push(
                target_id,
                AskedQuestion {
                    skill_name: None,
                    callback_id,
                    exchange_id,
                    asker: Asker::User(user_id),
                    fork_id,
                    question,
                    options,
                    asked_at: js_sys::Date::now(),
                    status: AskedQuestionStatus::Pending,
                },
            );
        }
        SseEvent::UserCallbackFulfilled {
            callback_id,
            user_id,
            response,
            options,
        } => {
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &callback_id,
                AskedQuestionStatus::Resolved {
                    response: response.clone(),
                    options,
                    at: now,
                },
            );
            handle_user_callback_fulfilled(ctx, user_id, response);
        }
        SseEvent::UserCallbackFailed {
            callback_id,
            user_id,
            reason,
        } => {
            let now = js_sys::Date::now();
            ctx.asked_questions.clone().write().update_status(
                &callback_id,
                AskedQuestionStatus::Failed {
                    reason: reason.clone(),
                    at: now,
                },
            );
            handle_user_callback_failed(ctx, user_id, reason);
        }
        SseEvent::GithubConnected {
            github_login,
            by_user_id,
        } => handle_github_connected(ctx, github_login, by_user_id),
        SseEvent::GithubDisconnected { by_user_id } => handle_github_disconnected(ctx, by_user_id),
        SseEvent::GithubAppProvisioned {
            owner_login,
            by_user_id,
        } => handle_github_app_provisioned(ctx, owner_login, by_user_id),
        SseEvent::GithubAppDeprovisioned { by_user_id } => {
            handle_github_app_deprovisioned(ctx, by_user_id)
        }
        SseEvent::GithubPatUpdated { login, by_user_id } => {
            handle_github_pat_updated(ctx, login, by_user_id)
        }
        SseEvent::GithubPatCleared { by_user_id } => handle_github_pat_cleared(ctx, by_user_id),
        SseEvent::GithubAuthModeChanged { mode, by_user_id } => {
            handle_github_auth_mode_changed(ctx, mode, by_user_id)
        }
        SseEvent::IntegrationCreated { agent_id, id } => {
            handle_integration_created(ctx, agent_id, id)
        }
        SseEvent::IntegrationUpdated { id, agent_id, .. } => {
            handle_integration_updated(ctx, id, agent_id)
        }
        SseEvent::IntegrationDetached { id, agent_id } => {
            handle_integration_detached(ctx, id, agent_id)
        }
        SseEvent::IntegrationDeleted { id, agent_id, .. } => {
            handle_integration_deleted(ctx, id, agent_id)
        }
        SseEvent::IntegrationTestFailed { reason, .. } => {
            handle_integration_test_failed(ctx, reason)
        }
        SseEvent::IntegrationAuthorizationRequired {
            id,
            agent_id,
            integration_name,
            inline,
        } => handle_integration_authorization_required(ctx, id, agent_id, integration_name, inline),
        SseEvent::TriggerFired {
            agent_id,
            kind,
            integration_id,
        } => {
            let mut integrations = ctx.integrations;
            handle_trigger_fired(
                &mut integrations.write(),
                &agent_id,
                &kind,
                integration_id.as_deref(),
            );
        }
        SseEvent::DispatcherPaused { paused_since } => handle_dispatcher_paused(ctx, paused_since),
        SseEvent::DispatcherResumed => handle_dispatcher_resumed(ctx),
        SseEvent::ProviderKeyUpdated { provider, kind, .. } => {
            handle_provider_key_updated(ctx, provider, kind)
        }
        SseEvent::TierModelsUpdated {
            tier,
            model,
            set_by_user_id,
        } => handle_tier_models_updated(ctx, tier, model, set_by_user_id),
        SseEvent::DefaultTierUpdated { tier, .. } => handle_default_tier_updated(ctx, tier),
        SseEvent::ReasoningEffortUpdated { value, .. } => {
            handle_reasoning_effort_updated(ctx, value)
        }
        SseEvent::ModelsUpdated { .. } => handle_models_updated(ctx),
        SseEvent::CodexAuthInvalidated {} => handle_codex_auth_invalidated(ctx),
        SseEvent::HostGrantGranted { .. } | SseEvent::HostGrantRevoked { .. } => {
            bump_rev(ctx.host_grants_rev, |r| r.0 = r.0.wrapping_add(1))
        }
        SseEvent::ModelContextUpdated { .. } => handle_model_context_updated(ctx),
        SseEvent::WebSearchUpdated { .. } => handle_web_search_updated(ctx),
        // Blocks are logged in Settings → Tool approval, never toasted.
        SseEvent::ToolBlocked { .. } => {
            bump_rev(ctx.tool_approval_rev, |r| r.0 = r.0.wrapping_add(1))
        }
        SseEvent::SkillInvoked { caller_id, fork_id } => {
            if let Some(fork_id) = fork_id {
                let target = ctx
                    .graph
                    .read()
                    .nodes
                    .get(&fork_id)
                    .and_then(|node| node.ephemeral_parent_id.clone())
                    .unwrap_or(caller_id);
                *ctx.asked_questions
                    .clone()
                    .write()
                    .invalidations
                    .entry(target)
                    .or_default() += 1;
            }
        }
        SseEvent::SkillCreated { .. }
        | SseEvent::SkillUpdated { .. }
        | SseEvent::SkillDeleted { .. }
        | SseEvent::SkillAttached { .. }
        | SseEvent::SkillDetached { .. } => {
            bump_rev(ctx.skill_loadout_rev, |r| r.0 = r.0.wrapping_add(1))
        }
    }
}
/// Resources key on the revision; bumping it is the whole refresh.
fn bump_rev<T: 'static>(mut rev: Signal<T>, bump: impl FnOnce(&mut T)) {
    if let Ok(mut r) = rev.try_write() {
        bump(&mut r);
    }
}

fn work_drop_agent(ctx: SseSignals, id: &str) {
    let mut work = ctx.work;
    let mut w = work.write();
    w.graph.remove_agent(id);
    w.invalidate();
}

fn schedule_reconnect(ctx: SseSignals) {
    let generation = ctx.conn.peek().generation;
    let mut conn = ctx.conn;
    {
        let mut c = conn.write();
        if c.reconnecting {
            return;
        }
        c.reconnecting = true;
    }

    wasm_bindgen_futures::spawn_local(async move {
        if conn.peek().generation != generation {
            return;
        }
        let attempts = {
            let mut c = conn.write();
            c.reconnect_attempts += 1;
            c.reconnect_attempts
        };

        let delay = BASE_DELAY_MS
            .saturating_mul(2u32.saturating_pow(attempts.saturating_sub(1)))
            .min(MAX_BACKOFF_MS);

        crate::trace!("[SSE] reconnecting in {}ms (attempt {})", delay, attempts);

        gloo_timers::future::TimeoutFuture::new(delay).await;

        if conn.peek().generation != generation {
            return;
        }
        if conn.read().sse_connected {
            conn.write().reconnecting = false;
            return;
        }

        conn.write().reconnecting = false;
        connect_sse(ctx);
    });
}

fn update_timestamp(conn: &mut Signal<ConnectionState>) {
    conn.write().last_event_at = Some(js_sys::Date::now() / 1000.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_configuration_and_all_skill_mutations_are_subscribed() {
        for name in [
            "agent.updated",
            "skill.invoked",
            "skill.created",
            "skill.updated",
            "skill.deleted",
            "skill.attached",
            "skill.detached",
        ] {
            assert!(EVENT_NAMES.contains(&name), "{name} is not subscribed");
        }
    }

    #[test]
    fn every_integration_membership_event_is_subscribed() {
        for name in [
            "integration.created",
            "integration.updated",
            "integration.detached",
            "integration.deleted",
        ] {
            assert!(EVENT_NAMES.contains(&name), "{name} is not subscribed");
        }
    }

    #[test]
    fn every_compaction_event_is_subscribed() {
        // EventSource only delivers events we register by name; drop one and
        // its handler is dead code — the compaction ring never clears.
        for name in [
            "agent.compaction_started",
            "agent.compaction_completed",
            "agent.compaction_failed",
            "agent.history_reverted",
        ] {
            assert!(EVENT_NAMES.contains(&name), "{name} is not subscribed");
        }
    }

    #[test]
    fn lost_stream_end_does_not_join_two_turns_across_reconnect() {
        fn root() -> Element {
            let mut ctx = SseSignals::provide_defaults();
            ctx.history_stream.write().set_connected(true);
            handle_stream_chunk(ctx, "a".into(), "partial".into());
            handle_reasoning_chunk(ctx, "a".into(), "thinking".into());
            disconnect(ctx);
            assert!(ctx.streaming.peek().reasoning.is_empty());
            ctx.history_stream.write().set_connected(true);
            handle_stream_chunk(ctx, "a".into(), "fresh".into());
            assert_eq!(ctx.streaming.peek().streams["a"], "fresh");
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn signing_out_retires_old_transport_and_discards_scoped_history() {
        fn root() -> Element {
            let mut ctx = SseSignals::provide_defaults();
            ctx.history_stream.write().sync_user(Some("alice"));
            ctx.history_stream.write().set_connected(true);
            ctx.streaming
                .write()
                .streams
                .insert("a".into(), "old".into());
            ctx.inbox_stream
                .write()
                .push_removed("a".into(), "message".into());
            let prior = ctx.conn.peek().generation;
            let epoch = ctx.history_stream.peek().epoch("a");
            change_viewer(ctx, None);
            assert_ne!(ctx.conn.peek().generation, prior);
            assert_ne!(ctx.history_stream.peek().epoch("a"), epoch);
            assert!(!ctx.history_stream.peek().connected);
            assert!(ctx.streaming.peek().streams.is_empty());
            assert!(ctx.inbox_stream.peek().removed_ids.is_empty());
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn history_decode_preserves_order_and_repairs_bad_frames() {
        fn root() -> Element {
            let ctx = SseSignals::provide_defaults();
            let stream = ctx.history_stream;
            let frame = r#"{"type":"agent_history_updated","agent_id":"a","entry":{"role":"Assistant","created_at":1.0,"content":"ok","seq":9223372036854775807}}"#;
            dispatch_data("agent.history_updated", frame, ctx);
            assert_eq!(stream.peek().assistant_sequence["a"], i64::MAX);
            let bad = frame.replace("9223372036854775807", "9223372036854775808");
            dispatch_data("agent.history_updated", &bad, ctx);
            dispatch_data("agent.history_reverted", "{", ctx);
            dispatch_data("agent.compaction_completed", "{", ctx);
            dispatch_data("workstream.dissolved", "{", ctx);
            assert_eq!(stream.peek().decode_revision, 3);
            assert_eq!(stream.peek().buffers["a"].len(), 1);
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn workstream_frames_set_and_clear_the_node_membership() {
        fn root() -> Element {
            let mut ctx = SseSignals::provide_defaults();
            ctx.graph.write().nodes.insert(
                "a".into(),
                AgentNode::new("a".into(), "Atlas".into(), None, None, None),
            );
            for (name, kind, workstream) in [
                (
                    "agent.workstream_entered",
                    "agent_workstream_entered",
                    Some("ws"),
                ),
                ("agent.workstream_exited", "agent_workstream_exited", None),
            ] {
                let frame = format!(r#"{{"type":"{kind}","id":"a","workstream":"ws"}}"#);
                dispatch_data(name, &frame, ctx);
                assert_eq!(
                    ctx.graph.peek().nodes["a"].workstream.as_deref(),
                    workstream
                );
            }
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn agent_errors_link_by_id_without_repeating_details_or_paired_events() {
        fn root() -> Element {
            let mut ctx = SseSignals::provide_defaults();
            for id in ["a", "b"] {
                ctx.graph.write().nodes.insert(
                    id.into(),
                    AgentNode::new(id.into(), "Atlas".into(), None, None, None),
                );
                dispatch(
                    SseEvent::AgentProviderError {
                        id: id.into(),
                        detail: "provider detail".into(),
                        retrying: false,
                    },
                    ctx,
                );
                dispatch(
                    SseEvent::AgentErrored {
                        id: id.into(),
                        error_message: "turn detail".into(),
                    },
                    ctx,
                );
                assert_eq!(
                    ctx.graph.peek().nodes[id].error_message.as_deref(),
                    Some("turn detail")
                );
            }
            let state = ctx.toasts.peek();
            assert_eq!(state.toasts.len(), 2);
            for (toast, id) in state.toasts.iter().zip(["a", "b"]) {
                assert_eq!(toast.kind, ToastKind::Error);
                assert_eq!(toast.message, "Atlas encountered an error");
                assert_eq!(toast.agent_id.as_deref(), Some(id));
            }
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn tool_blocked_refreshes_decisions_without_a_toast() {
        fn root() -> Element {
            let ctx = SseSignals::provide_defaults();
            let toasts = ctx.toasts;
            let rev = ctx.tool_approval_rev;
            let event: SseEvent = serde_json::from_str(
                r#"{"type":"tool_blocked","agent_id":"a","tool":"bash","reason":"denied"}"#,
            )
            .unwrap();
            dispatch(event, ctx);
            assert!(toasts.peek().toasts.is_empty());
            assert_eq!(rev.peek().0, 1);
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }
}

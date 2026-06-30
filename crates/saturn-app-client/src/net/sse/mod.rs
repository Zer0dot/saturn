use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::*;
use crate::net::api::BASE_URL;

mod agent_lifecycle;
mod callbacks;
mod history_stream;
mod integrations;
mod messages;
mod misc;
mod workstream;

use agent_lifecycle::*;
use callbacks::*;
use history_stream::*;
use integrations::*;
use messages::*;
use misc::*;
use workstream::*;

const BASE_DELAY_MS: u32 = 1_000;
const MAX_BACKOFF_MS: u32 = 30_000;

/// All context signals needed by SSE event handlers.
#[derive(Clone, Copy)]
pub struct SseSignals {
    pub graph: Signal<GraphState>,
    pub positions: Signal<NodePositions>,
    pub sim: Signal<SimState>,
    pub conn: Signal<ConnectionState>,
    pub dispatcher: Signal<DispatcherState>,
    pub workstreams: Signal<WorkstreamState>,
    pub ui: Signal<UiState>,
    pub particles: Signal<ParticleState>,
    pub history_stream: Signal<HistoryStreamState>,
    pub inbox_stream: Signal<InboxStreamState>,
    pub streaming: Signal<StreamingState>,
    pub ask_user: Signal<AskUserState>,
    pub asked_edges: Signal<AskedEdgesState>,
    pub asked_questions: Signal<AskedQuestionsState>,
    pub files: Signal<FilesState>,
    pub github_auth: Signal<GithubAuthState>,
    pub toasts: Signal<ToastState>,
    pub users: Signal<UsersState>,
    pub current_user: Signal<CurrentUserState>,
    pub integrations: Signal<IntegrationsState>,
    pub provider_keys: Signal<ProviderKeysState>,
    pub tier_models: Signal<TierModelsState>,
    pub models_registry: Signal<ModelsState>,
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
    "agent.errored",
    "agent.history_updated",
    "workstream.dissolved",
    "agent.compaction_started",
    "agent.compaction_completed",
    "agent.interrupted",
    "agent.stopped",
    // `agents.stopped_all` + `agents.inboxes_cleared` are deliberately NOT
    // registered. The per-agent companions (`agent.stopped` + per-row
    // `message.deleted { reason: "cleared" }`) drive node visual state; the
    // aggregate events are operator-toast-only and each toolbar handler uses
    // the HTTP response body directly. Add handlers here if multiplayer wants
    // other viewers to see "operator wiped everything" feedback.
    "agent.stream_chunk",
    "agent.reasoning_chunk",
    "agent.stream_end",
    "github.connected",
    "github.disconnected",
    "github.app_provisioned",
    "github.app_deprovisioned",
    "integration.created",
    "integration.updated",
    "integration.deleted",
    "integration.test_failed",
    "trigger.fired",
    "dispatcher.paused",
    "dispatcher.resumed",
    "provider_key.updated",
    "settings.tier_models_updated",
    "settings.default_tier_updated",
    "settings.reasoning_effort_updated",
    "models.updated",
];

/// Connect to the SSE event stream and dispatch events to state signals.
pub fn connect_sse(ctx: SseSignals) {
    let mut conn = ctx.conn;
    let url = format!("{BASE_URL}/events");
    let init = web_sys::EventSourceInit::new();
    init.set_with_credentials(true);
    let es = match web_sys::EventSource::new_with_event_source_init_dict(&url, &init) {
        Ok(es) => es,
        Err(_) => {
            conn.write().sse_connected = false;
            schedule_reconnect(ctx);
            return;
        }
    };

    let es_rc = Rc::new(es);

    let mut dispatcher_bootstrap = ctx.dispatcher;
    let ui_open = ctx.ui;
    let mut asked_reconnect = ctx.asked_questions;
    let on_open = Closure::<dyn FnMut()>::new(move || {
        let mut c = conn.write();
        c.sse_connected = true;
        c.reconnect_attempts = 0;
        c.reconnecting = false;
        drop(c);
        // Dispatcher pause is in-memory only Saturn-side, so the state can flip
        // during our disconnect window. Re-fetch on every (re)connect so the
        // banner reflects truth instead of relying on whatever the last
        // observed SSE event said.
        wasm_bindgen_futures::spawn_local(async move {
            if let Ok(status) = crate::net::api::fetch_dispatcher_status().await {
                if let Ok(mut d) = dispatcher_bootstrap.try_write() {
                    d.paused = status.paused;
                    d.paused_since = status.paused_since;
                }
            }
        });
        // Re-backfill the open agent's Asked tab: asks created (or resolved)
        // during the disconnect window never arrived via SSE. Cursor-preserving
        // (`merge_refresh`) so scroll pagination is undisturbed; the upsert
        // dedups against rows already shown.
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
    on_open.forget();

    let es_for_error = es_rc.clone();
    let on_error = Closure::<dyn FnMut()>::new(move || {
        let ready_state = es_for_error.ready_state();
        conn.write().sse_connected = false;
        if ready_state == 2 {
            es_for_error.close();
            schedule_reconnect(ctx);
        }
    });
    es_rc.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    on_error.forget();

    // One named listener per event for browser-side filtering, but each
    // listener parses the payload once and forwards the typed variant to
    // the central dispatch.
    for name in EVENT_NAMES {
        register_event(&es_rc, name, ctx);
    }
}

fn register_event(es: &web_sys::EventSource, event_name: &str, ctx: SseSignals) {
    let name_owned = event_name.to_string();
    let closure =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |evt: web_sys::MessageEvent| {
            if let Some(data) = evt.data().as_string() {
                match serde_json::from_str::<SseEvent>(&data) {
                    Ok(parsed) => {
                        if matches!(
                            parsed,
                            SseEvent::AgentStatusChanged { .. }
                                | SseEvent::AgentTerminated { .. }
                                | SseEvent::AgentErrored { .. }
                                | SseEvent::AgentStopped { .. }
                                | SseEvent::AgentInterrupted { .. }
                        ) {
                            crate::trace!("[SSE rx] {} {}", name_owned, data);
                        }
                        dispatch(parsed, ctx);
                    }
                    Err(e) => {
                        crate::trace_warn!(
                            "[SSE parse error] event={} err={} data={}",
                            name_owned,
                            e,
                            data
                        );
                    }
                }
                let mut conn = ctx.conn;
                update_timestamp(&mut conn);
            }
        });
    es.add_event_listener_with_callback(event_name, closure.as_ref().unchecked_ref())
        .unwrap();
    closure.forget();
}

fn dispatch(event: SseEvent, ctx: SseSignals) {
    match event {
        SseEvent::AgentSpawned {
            id,
            parent_id,
            title,
            role,
            ephemeral_parent_id,
        } => handle_agent_spawned(ctx, id, parent_id, title, role, ephemeral_parent_id),
        SseEvent::AgentTerminated { id, .. } => handle_agent_terminated(ctx, id),
        SseEvent::AgentRestored { id, title, role } => handle_agent_restored(ctx, id, title, role),
        SseEvent::AgentWorkstreamEntered { id, workstream } => {
            handle_workstream_entered(ctx, id, workstream)
        }
        SseEvent::AgentWorkstreamExited { id, workstream } => {
            handle_workstream_exited(ctx, id, workstream)
        }
        SseEvent::MessageSent {
            id,
            sender,
            to,
            msg_type,
            payload,
            created_at,
            workstream: _,
            attachments,
        } => handle_message_sent(
            ctx,
            id,
            sender,
            to,
            msg_type,
            payload,
            created_at,
            attachments,
        ),
        SseEvent::MessageProcessed { id, agent_id } => handle_message_processed(ctx, id, agent_id),
        SseEvent::MessageDeleted { id, agent_id, .. } => handle_message_deleted(ctx, id, agent_id),
        SseEvent::CallbackCreated { id, from, to } => handle_callback_created(ctx, id, from, to),
        SseEvent::CallbackFulfilled {
            id,
            response,
            options,
        } => {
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
        SseEvent::AgentStatusChanged { id, status } => handle_status_changed(ctx, id, status),
        SseEvent::AgentErrored { id, error_message } => {
            handle_agent_errored(ctx, id, error_message)
        }
        SseEvent::WorkstreamDissolved { workstream } => {
            handle_workstream_dissolved(ctx, workstream)
        }
        SseEvent::AgentCompactionStarted { agent_id, .. } => {
            handle_compaction_started(ctx, agent_id)
        }
        SseEvent::AgentCompactionCompleted { agent_id, .. } => {
            handle_compaction_completed(ctx, agent_id)
        }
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
            asker_id,
            target_id,
            fork_id,
            callback_id,
            question,
            options,
        } => {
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
                    callback_id,
                    asker: Asker::Agent(asker_id),
                    fork_id,
                    question,
                    options,
                    asked_at: js_sys::Date::now(),
                    status: AskedQuestionStatus::Pending,
                },
            );
        }
        // No asked-edge for user-asker: no user node to anchor to. The fork
        // orbiting the target already conveys "something is happening at that
        // target". Asker provenance + Q&A history lives in the Asked tab.
        SseEvent::UserAskAgent {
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
                    callback_id,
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
        SseEvent::IntegrationCreated { agent_id, .. } => handle_integration_created(ctx, agent_id),
        SseEvent::IntegrationUpdated { id, agent_id, .. } => {
            handle_integration_updated(ctx, id, agent_id)
        }
        SseEvent::IntegrationDeleted { id, agent_id, .. } => {
            handle_integration_deleted(ctx, id, agent_id)
        }
        SseEvent::IntegrationTestFailed { reason, .. } => {
            handle_integration_test_failed(ctx, reason)
        }
        SseEvent::TriggerFired { agent_id, .. } => handle_trigger_fired(ctx, agent_id),
        SseEvent::DispatcherPaused { paused_since } => handle_dispatcher_paused(ctx, paused_since),
        SseEvent::DispatcherResumed => handle_dispatcher_resumed(ctx),
        SseEvent::ProviderKeyUpdated { provider, kind, .. } => {
            handle_provider_key_updated(ctx, provider, kind)
        }
        SseEvent::TierModelsUpdated { tier, model, .. } => {
            handle_tier_models_updated(ctx, tier, model)
        }
        SseEvent::DefaultTierUpdated { tier, .. } => handle_default_tier_updated(ctx, tier),
        SseEvent::ReasoningEffortUpdated { value, .. } => {
            handle_reasoning_effort_updated(ctx, value)
        }
        SseEvent::ModelsUpdated { .. } => handle_models_updated(ctx),
    }
}
fn schedule_reconnect(ctx: SseSignals) {
    let mut conn = ctx.conn;
    {
        let mut c = conn.write();
        if c.reconnecting {
            return;
        }
        c.reconnecting = true;
    }

    wasm_bindgen_futures::spawn_local(async move {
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

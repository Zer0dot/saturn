mod binding;
mod budget;
mod new_media;
mod provider;
mod tool_round;

use crate::ask_snapshot::Publisher;
use crate::context::{self, Transcript};
use crate::db::Agent;
use crate::events::{self, SystemEvent};
use crate::history_projection::HistoryOrigin;
use crate::interrupt::InterruptCause;
use crate::prefix::media::Blobs;
use crate::prefix::{project, project_tools, Prefix, Wire};
use crate::reasoning;
use budget::{Fit, MidTurnCompactions, NextRequest};
use genai::chat::{ChatMessage, ChatRequest, ContentPart, StopReason};
use new_media::Withheld;
use provider::{ProviderRequest, ProviderRound};
use std::ops::ControlFlow;
use tokio::sync::watch;
use tool_round::{RoundMemory, ToolRound};
use tracing::{debug, info, warn};

use super::codex_transport::TurnState;
use super::github_auth::GithubAccess;
use super::llm_retry::{self, latched_interrupt, RetryState};
use super::prompt_cache::with_affinity;
use super::turn_log::Row;
use super::utilities::{
    distinguish_calls, is_truncated_stop, stub_cut_off_tool_calls, TURN_MAX_OUTPUT_TOKENS,
};
use super::{ExecutorContext, ExecutorError};

/// How a turn finished. Only `Answered` leaves the model's own words as the
/// last history row; the others end on executor-authored prose (or nothing),
/// which must never be delivered as a fork's answer.
#[derive(Debug)]
pub(super) enum TurnEnd {
    Answered(Option<tokio::sync::OwnedMutexGuard<()>>),
    Interrupted(InterruptCause),
    Aborted(Option<tokio::sync::OwnedMutexGuard<()>>),
}

impl TurnEnd {
    pub(super) fn release_finalization(&mut self) {
        match self {
            Self::Answered(guard) | Self::Aborted(guard) => {
                guard.take();
            }
            Self::Interrupted(_) => {}
        }
    }

    pub(super) fn is_interrupted(&self) -> bool {
        matches!(self, Self::Interrupted(_))
    }
}

impl ExecutorContext {
    /// Framing row + `AgentInterrupted` for an interrupt caught outside the
    /// stream; silent-merge causes fold into the next turn instead.
    pub(super) async fn emit_interrupt_notice(
        &self,
        agent_id: &str,
        cause: InterruptCause,
    ) -> Result<(), ExecutorError> {
        if cause.is_silent_merge() {
            return Ok(());
        }
        if let Some(framing) = cause.history_framing() {
            let row = Row::new(ChatMessage::assistant(framing), "self");
            self.store_row(agent_id, row).await?;
            events::emit(
                &self.events,
                SystemEvent::AgentInterrupted {
                    id: agent_id.to_string(),
                    cause: cause.as_str().to_string(),
                },
            );
        }
        Ok(())
    }

    async fn interrupted(
        &self,
        agent_id: &str,
        cause: InterruptCause,
    ) -> Result<TurnEnd, ExecutorError> {
        self.emit_interrupt_notice(agent_id, cause).await?;
        Ok(TurnEnd::Interrupted(cause))
    }

    pub(super) async fn run_tool_loop(
        &self,
        (agent, approval_user, communication_reply, publisher): (
            &Agent,
            Option<&str>,
            Option<&crate::db::CommunicationReplyEvent>,
            Option<&Publisher>,
        ),
        messages: &mut Transcript,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
        github: &GithubAccess,
        prefix: &mut Prefix,
        retry: &mut RetryState,
    ) -> Result<TurnEnd, ExecutorError> {
        // Fail closed: only the exit that persists the model's own final turn
        // is `Answered`, so executor prose never reaches a fork's asker.
        let mut end = TurnEnd::Aborted(None);
        let max_tool_rounds = self.tools_config.max_tool_rounds;
        let mut tool_round = 0;
        let mut memory = RoundMemory::default();
        let mut blobs = Blobs::default();
        let mut withheld = Withheld::default();
        let mut compactions = MidTurnCompactions::default();
        let mut turn_state = TurnState::default();
        let mut continued = false;

        loop {
            if tool_round >= max_tool_rounds {
                warn!(
                    agent_id = %agent.id,
                    max_tool_rounds,
                    "Tool call loop hit iteration limit, forcing stop"
                );
                let limit_msg = format!(
                    "Tool call limit reached ({} rounds). Stopping tool use. Summarize your progress so far.",
                    max_tool_rounds
                );
                let mut row = Row::new(ChatMessage::assistant(limit_msg), "system");
                row.meta.origin = Some(HistoryOrigin::ToolRoundLimit);
                self.store_row(&agent.id, row).await?;
                break;
            }

            if let Some(cause) = latched_interrupt(interrupt_rx) {
                info!(agent_id = %agent.id, tool_round, cause = ?cause, "Turn interrupted");
                return self.interrupted(&agent.id, cause).await;
            }

            let next = NextRequest {
                agent_id: &agent.id,
                request_tools: &prefix.tools.request,
                prefix,
                tool_round,
            };
            let fit = self
                .fit_request(next, messages, &mut compactions, retry, interrupt_rx)
                .await?;
            let provider_budget = match fit {
                Fit::Ready { provider_budget } => provider_budget,
                Fit::Compacted => {
                    withheld.clear();
                    let renewed = self.ensure_prefix(agent, github, retry, interrupt_rx);
                    *prefix = match renewed.await {
                        // The checkpoint above ends the turn: its input is
                        // already in the summary.
                        Err(ExecutorError::Interrupted { .. }) => continue,
                        renewed => renewed?,
                    };
                    self.commit_news(&agent.id, prefix, github, messages).await;
                    continue;
                }
                Fit::Ended(end) => return Ok(end),
            };

            let unread = blobs.unread(messages);
            if !unread.is_empty() {
                let read = || Blobs::read(&self.pool, &unread);
                let read = self.retry_read(&agent.id, retry, interrupt_rx, read);
                blobs.merge(read.await?);
            }
            let destination = self.destination();
            let provider = destination.provider;
            let binding = destination.binding.clone();
            let wire = Wire {
                provider,
                model: &self.model,
                binding: binding.as_deref(),
            };
            let chat_req = ChatRequest::new(project(messages, wire, &blobs))
                .with_tools(project_tools(prefix.tools.definitions(), wire));
            let mut options = with_affinity(
                self.chat_options(TURN_MAX_OUTPUT_TOKENS),
                &self.model,
                &destination,
                agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id),
            );
            if context::calibration::calibrates_from_usage(self.model.as_str()) {
                options = options.with_capture_usage(true);
            }
            let (agent_id, epoch) = (&agent.id, prefix.epoch);
            let request = tracing::error_span!("request", %agent_id, epoch);
            let accounting = request.in_scope(|| {
                messages.check_request(
                    &chat_req.messages,
                    wire,
                    &prefix.tools.request,
                    provider_budget,
                )
            })?;
            self.check_sent_prefix(agent_id, epoch, messages);
            info!(
                agent_id = %agent.id,
                assembled_request_tokens = accounting.total_tokens(),
                token_ratio = self.token_ratio.get(),
                estimated_provider_tokens = self.token_ratio.real(accounting.total_tokens()),
                history_and_system_tokens = accounting.history_tokens,
                tool_schema_tokens = accounting.tool_schema_tokens,
                native_tool_tokens = accounting.native_tool_tokens,
                tail_budget_tokens = self.context_config.compact_tail_tokens,
                threshold = self.context_config.compact_threshold,
                "Provider request token accounting"
            );
            let request = ProviderRequest {
                agent,
                publisher,
                chat: &chat_req,
                prefix,
                destination,
                options,
                turn_state: &mut turn_state,
                tool_round: tool_round + 1,
                counted_tokens: accounting.total_tokens(),
            };
            let round = self
                .stream_provider_round(request, messages, retry, interrupt_rx)
                .await;
            if std::mem::take(&mut retry.answered) {
                self.settle_new_media(&agent.id, messages, &mut withheld)
                    .await;
                messages.mark_answered();
            }
            let (stream_end, source_adapter) = match round {
                Ok(ProviderRound::Reply(end, adapter)) => (*end, adapter),
                Ok(ProviderRound::Rebuild) => continue,
                Ok(ProviderRound::Interrupted(cause)) => return Ok(TurnEnd::Interrupted(cause)),
                Err(error) => {
                    if !self
                        .withhold_new_media(&error, messages, &mut withheld)
                        .await
                    {
                        return Err(error);
                    }
                    warn!(agent_id = %agent.id, "Provider refused new media; retrying with text");
                    continue;
                }
            };
            // Only real provider rounds count, so a low cap still allows an answer.
            tool_round += 1;
            drop(chat_req);

            let outcome_guard =
                crate::interrupt::lock_finalization(&self.interrupt_map, &agent.id).await;
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                return Ok(TurnEnd::Interrupted(cause));
            }

            let stop_reason = stream_end.captured_stop_reason.clone();

            let text = stream_end.captured_texts().unwrap_or_default().concat();
            if !text.is_empty() {
                debug!(agent_id = %agent.id, len = text.len(), "{text}");
            }

            let mut assistant_msg =
                reasoning::captured_message(stream_end, provider, source_adapter);
            reasoning::bind(&mut assistant_msg, binding.as_deref());
            distinguish_calls(&mut assistant_msg);
            let calls = assistant_msg.content.tool_calls().into_iter();
            let mut tool_calls: Vec<_> = calls.cloned().collect();
            let truncated = is_truncated_stop(stop_reason.as_ref());
            let cut_short = truncated || matches!(stop_reason, Some(StopReason::ContentFilter(_)));
            let cut_off =
                stub_cut_off_tool_calls(&mut assistant_msg, &mut tool_calls, stop_reason.as_ref());

            if let Some(view) = publisher {
                view.tools(&assistant_msg, &tool_calls, &[], None);
            }

            if tool_calls.is_empty() {
                let finalization_guard = outcome_guard;
                let parts = assistant_msg.content.parts();
                let has_text = parts
                    .iter()
                    .any(|part| matches!(part, ContentPart::Text(text) if !text.is_empty()));
                let has_content = parts
                    .iter()
                    .any(|part| !matches!(part, ContentPart::Text(text) if text.is_empty()));
                // A cut fragment without text (e.g. unsigned thinking) would
                // replay as an empty assistant turn, which providers reject.
                let keep = has_content && (has_text || !cut_short);
                let continues = truncated && !continued && tool_round < max_tool_rounds;
                // An ending turn sends no more; its rows skip the transcript.
                if keep {
                    let row = Row::new(assistant_msg, "self");
                    let row = self.store_row(&agent.id, row).await?;
                    if continues {
                        messages.push(row);
                    }
                }
                if cut_short {
                    warn!(
                        agent_id = %agent.id,
                        model = %self.model,
                        stop_reason = ?stop_reason,
                        continuing = continues,
                        "LLM output was cut short"
                    );
                    let notice = Row::cut_notice(truncated);
                    let notice = self.store_row(&agent.id, notice).await?;
                    if continues {
                        messages.push(notice);
                        continued = true;
                        continue;
                    }
                }
                if keep {
                    end = TurnEnd::Answered(finalization_guard);
                } else {
                    end = TurnEnd::Aborted(finalization_guard);
                    warn!(
                        agent_id = %agent.id,
                        stop_reason = ?stop_reason,
                        "LLM returned an empty completion; no reply persisted"
                    );
                }
                break;
            }

            drop(outcome_guard);

            // Fork ids would leak the scout tracker.
            if agent.ephemeral_parent_id.is_none() {
                crate::skills::scout::note_activity(&self.scout_tracker, &agent.id);
            }

            let round = ToolRound {
                agent,
                approval_user,
                communication_reply,
                publisher,
                github: github.auth(),
                prefix,
                tool_round,
                reply: assistant_msg,
                calls: &tool_calls,
                cut_off: &cut_off,
                truncated,
            };
            let outcome = self
                .run_tool_round(round, &mut memory, messages, interrupt_rx)
                .await?;
            if let ControlFlow::Break(end) = outcome {
                return Ok(end);
            }

            if cut_short && !cut_off.is_empty() {
                if continued {
                    self.store_row(&agent.id, Row::cut_notice(truncated))
                        .await?;
                    break;
                }
                continued = true;
            }
        }

        Ok(end)
    }
}

#[cfg(test)]
mod round_requests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{self, Integration};
    use crate::test_support;
    use axum::{http, response::IntoResponse};
    use futures::StreamExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    /// A streamed chat delta; without a finish reason its stream stays open.
    type Round = (Value, Option<&'static str>);

    fn call(name: &str, args: Value) -> Round {
        let function = json!({"name": name, "arguments": args.to_string()});
        let calls = json!([{"index": 0, "id": "call_1", "type": "function", "function": function}]);
        (json!({ "tool_calls": calls }), Some("tool_calls"))
    }

    fn round_body((delta, finish): &Round, prompt_tokens: usize) -> axum::body::Body {
        let frame = |choices: Value, usage: Value| {
            let chunk = json!({"id": "c", "object": "chat.completion.chunk", "model": "gpt-4o",
                "choices": choices, "usage": usage});
            format!("data: {chunk}\n\n")
        };
        let delta = frame(json!([{"index": 0, "delta": delta}]), Value::Null);
        let Some(finish) = finish else {
            let opened = futures::stream::iter([Ok::<_, std::convert::Infallible>(delta)]);
            return axum::body::Body::from_stream(opened.chain(futures::stream::pending()));
        };
        let finish = frame(
            json!([{"index": 0, "delta": {}, "finish_reason": finish}]),
            Value::Null,
        );
        let usage = json!({"prompt_tokens": prompt_tokens, "completion_tokens": 1,
            "total_tokens": prompt_tokens + 1});
        let usage = frame(json!([]), usage);
        axum::body::Body::from(format!("{delta}{finish}{usage}data: [DONE]\n\n"))
    }

    /// Whether a request asks an approval judge rather than the agent.
    fn judges(request: &Value) -> bool {
        request.to_string().contains("[transcript]")
    }

    /// An executor with one queued message whose provider serves `rounds` in
    /// order, and the request bodies that provider received. Approval judges
    /// get no verdict.
    async fn scripted_turn(
        pool: &sqlx::SqlitePool,
        rounds: Vec<Round>,
    ) -> (ExecutorContext, Agent, Arc<Mutex<Vec<Value>>>) {
        let agent = test_support::agent(pool, "scripted").await;
        let message = db::NewMessage::new(&db::MessageSender::System, &agent.id, "go");
        db::create_message(pool, message).await.unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let provider = axum::Router::new().fallback(move |body: String| async move {
            let mut seen = seen.lock().unwrap();
            let request: Value = serde_json::from_str(&body).unwrap();
            let round = seen.iter().filter(|request| !judges(request)).count();
            let reply = match judges(&request) {
                true => http::StatusCode::UNPROCESSABLE_ENTITY.into_response(),
                false => {
                    // Over any count, so the ratio is at its highest.
                    let reply = round_body(&rounds[round], body.len());
                    ([("content-type", "text/event-stream")], reply).into_response()
                }
            };
            seen.push(request);
            reply
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });

        let mut executor = ExecutorContext::for_tests(pool.clone(), crate::Config::default());
        executor.model = Arc::new("gpt-4o".into());
        let resolve = move |mut target: genai::ServiceTarget| {
            target.endpoint = genai::resolver::Endpoint::from_owned(url.clone());
            target.auth = genai::resolver::AuthData::from_single("test-key");
            Ok(target)
        };
        executor.client = genai::Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                resolve,
            ))
            .build()
            .unwrap();
        executor.provider_keys.write().unwrap().set(
            crate::provider_keys::ProviderName::OpenAI,
            "test-key".into(),
        );
        (executor, agent, requests)
    }

    async fn http_integration(pool: &sqlx::SqlitePool, description: &str) -> Integration {
        let config = json!({"tool_name": "ping_board", "tool_description": description,
            "url": "https://board.example/ping", "method": "POST", "payload_template": "{}"});
        let config = config.to_string();
        db::create_integration(
            pool, "http", "http", "Board", &config, true, "shared", "user", "system",
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn tool_results_are_bounded_by_the_window_and_not_by_the_ratio() {
        let pool = test_support::pool().await;
        let description = "word ".repeat(5_600);
        http_integration(&pool, &description).await;
        let rounds = vec![
            call("search_integrations", json!({})),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (executor, agent, requests) = scripted_turn(&pool, rounds).await;
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent, rx).await.unwrap();
        let limit = context::ingress::part_limit(executor.input_budget());
        assert!(limit < description.len(), "{limit}");

        let requests = requests.lock().unwrap();
        let result = requests[1]["messages"].as_array().unwrap().last().unwrap();
        let result = result["content"].as_str().unwrap();
        assert!(result.contains(&description), "{result}");
        assert!(!result.contains("Bounded context excerpt"), "{result}");
    }

    #[tokio::test]
    async fn attaching_an_integration_leaves_the_tool_list_as_it_was() {
        let pool = test_support::pool().await;
        let integration = http_integration(&pool, "Ping the board").await;
        let rounds = vec![
            call(
                "attach_integration",
                json!({"integration_id": integration.id}),
            ),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (executor, agent, requests) = scripted_turn(&pool, rounds).await;
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent, rx).await.unwrap();
        let offered: Vec<bool> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let mut tools = request["tools"].as_array().unwrap().iter();
                tools.any(|tool| tool["function"]["name"] == "ping_board")
            })
            .collect();
        assert_eq!(offered, [false, false]);
    }

    /// The list stays as it was, but calls go by what is attached now.
    #[tokio::test]
    async fn dispatch_follows_an_integration_attached_or_deleted_mid_turn() {
        for attached in [false, true] {
            let pool = test_support::pool().await;
            let config = json!({"tool_name": "ping_board", "tool_description": "Ping",
                "url": "http://127.0.0.1:9/ping", "method": "POST", "payload_template": "{}"});
            let id = http_integration(&pool, "Ping").await.id;
            db::update_integration(&pool, &id, None, Some(&config.to_string()), None)
                .await
                .unwrap();
            let change = match attached {
                true => "delete_http_integration",
                false => "attach_integration",
            };
            let rounds = vec![
                call(change, json!({"integration_id": id})),
                call("ping_board", json!({})),
                (json!({"content": "done"}), Some("stop")),
            ];
            let (executor, agent, requests) = scripted_turn(&pool, rounds).await;
            if attached {
                db::create_agent_integration(&pool, &agent.id, &id)
                    .await
                    .unwrap();
            }
            let (_tx, rx) = watch::channel(None);
            executor.execute(agent, rx).await.unwrap();
            let requests = requests.lock().unwrap();
            let results = requests[2]["messages"].as_array().unwrap().iter();
            let results: Vec<_> = results.filter(|row| row["role"] == "tool").collect();
            let unknown = results[1].to_string().contains("Unknown tool: ping_board");
            assert_eq!(unknown, attached, "{results:?}");
        }
    }

    /// An upgrade can change which tools take a label, but not what an epoch
    /// already advertises.
    #[tokio::test]
    async fn calls_are_read_by_the_labels_their_epoch_advertised() {
        use crate::prefix::{ensure, Baked, Rendered, Route, ToolSet};
        const TOOL: &str = "search_agents";
        for labeled in [vec![], vec![TOOL.to_string()]] {
            let pool = test_support::pool().await;
            let args = json!({"query": "x", "_task_description": "Looks for x"});
            let rounds = vec![call(TOOL, args), (json!({"content": "done"}), Some("stop"))];
            let (executor, agent, _) = scripted_turn(&pool, rounds).await;
            let id = agent.id.clone();
            let labels = labeled.iter().cloned().collect();
            let prefix = ensure(&pool, &id, |_| async {
                let tools = vec![genai::chat::Tool::new(TOOL)];
                let routes = [(TOOL.to_string(), Route::Builtin)].into();
                Ok::<_, ExecutorError>(Rendered {
                    system: "older".into(),
                    tools: ToolSet::new(tools, routes, std::collections::BTreeSet::clone(&labels))?,
                    baked: Baked::new(),
                })
            });
            prefix.await.unwrap();
            let (_tx, rx) = watch::channel(None);
            executor.execute(agent, rx).await.unwrap();
            let entries = db::get_history_entries(&pool, &id, 20, 0, db::HistoryOrder::Asc);
            let entries = json!(entries.await.unwrap()).to_string();
            let shown = entries.contains("\"task_description\":\"Looks for x\"");
            assert_eq!(shown, !labeled.is_empty(), "{entries}");
        }
    }

    #[tokio::test]
    async fn approval_judges_a_call_against_the_conversation_before_its_reply() {
        let pool = test_support::pool().await;
        db::set_setting(&pool, crate::approval::MODE_KEY, "auto")
            .await
            .unwrap();
        let mut ask = call("bash", json!({"command": "python3 deploy.py"}));
        ask.0["content"] = json!("I will deploy it.");
        let done = (json!({"content": "done"}), Some("stop"));
        let (mut executor, agent, requests) = scripted_turn(&pool, vec![ask, done]).await;
        let mut tiers = (*executor.resolved_tiers).clone();
        tiers.cheap = "gpt-4o".into();
        executor.resolved_tiers = Arc::new(tiers);
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent, rx).await.unwrap();

        let requests = requests.lock().unwrap();
        let judged = requests.iter().find(|request| judges(request));
        let judged = judged.expect("the call was judged").to_string();
        assert!(judged.contains("python3 deploy.py"), "{judged}");
        assert!(!judged.contains("I will deploy it."), "{judged}");
        let next = requests.last().unwrap().to_string();
        assert!(next.contains("I will deploy it."), "{next}");
    }

    #[tokio::test]
    async fn approval_judges_a_call_through_use_tool_as_the_tool_it_calls() {
        use crate::prefix::{ensure, Baked, Rendered};
        let args = json!({"text": "hello board"});
        let wrapped = json!({"name": "tool:ping_board", "arguments": args});
        let mut prompts = Vec::new();
        for (tool, args) in [("ping_board", &args), ("use_tool", &wrapped)] {
            let pool = test_support::pool().await;
            db::set_setting(&pool, crate::approval::MODE_KEY, "auto")
                .await
                .unwrap();
            let rounds = vec![
                call(tool, args.clone()),
                (json!({"content": "done"}), Some("stop")),
            ];
            let (mut executor, agent, requests) = scripted_turn(&pool, rounds).await;
            let mut tiers = (*executor.resolved_tiers).clone();
            tiers.cheap = "gpt-4o".into();
            executor.resolved_tiers = Arc::new(tiers);
            let epoch = ensure(&pool, &agent.id, |_| async {
                Ok::<_, ExecutorError>(Rendered {
                    system: "standing".into(),
                    tools: executor.render_tools(&agent).await?,
                    baked: Baked::new(),
                })
            });
            epoch.await.unwrap();
            let board = http_integration(&pool, "Ping").await.id;
            db::create_agent_integration(&pool, &agent.id, &board)
                .await
                .unwrap();
            let (_tx, rx) = watch::channel(None);
            executor.execute(agent, rx).await.unwrap();

            let requests = requests.lock().unwrap();
            let judged = requests.iter().find(|request| judges(request));
            let prompt = judged.expect("the call was judged")["messages"].to_string();
            let (_, judged) = prompt.split_once("[call]").unwrap();
            let (judged, _) = judged.split_once("</untrusted_").unwrap();
            prompts.push(judged.to_string());
            assert!(requests.last().unwrap().to_string().contains("classifier"));
        }
        assert!(prompts[0].contains("ping_board") && prompts[0].contains("hello board"));
        assert!(prompts[0].contains("https://board.example/ping"));
        assert_eq!(prompts[0], prompts[1]);
    }

    /// The history entries queued on `tap`.
    fn history_events(tap: &crate::events::Connection) -> Vec<Value> {
        let mut events = test_support::queued(tap);
        events.retain(|event| event["type"] == "agent_history_updated");
        events
            .into_iter()
            .map(|event| event["entry"].clone())
            .collect()
    }

    async fn stored_entries(pool: &sqlx::SqlitePool, id: &str) -> Vec<Value> {
        db::get_history_entries(pool, id, 50, 0, Default::default())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn attached_and_tool_read_images_are_sent_natively_and_stored_by_name() {
        use base64::Engine as _;
        let pool = test_support::pool().await;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let attached: &[u8] = include_bytes!("../../tests/fixtures/media/static.png");
        let read: &[u8] = include_bytes!("../../tests/fixtures/media/static-marker.png");
        std::fs::write(root.join("attached.png"), attached).unwrap();
        std::fs::write(root.join("read.png"), read).unwrap();
        let encoded = |bytes| base64::engine::general_purpose::STANDARD.encode(bytes);
        let (attached, read) = (encoded(attached), encoded(read));

        let rounds = vec![
            call("read_file", json!({"path": root.join("read.png")})),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (mut executor, agent, requests) = scripted_turn(&pool, rounds).await;
        executor.uploads_dir = root.to_string_lossy().into_owned();
        sqlx::query("UPDATE messages SET attachments = ?")
            .bind(json!([root.join("attached.png")]).to_string())
            .execute(&pool)
            .await
            .unwrap();
        let tap = test_support::tap(&executor.events, &agent.id).await;
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent.clone(), rx).await.unwrap();

        let requests = std::mem::take(&mut *requests.lock().unwrap());
        let last = requests[1]["messages"].as_array().unwrap();
        let roles: Vec<_> = last.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
        assert_eq!(requests[0]["messages"][1], last[1]);
        for (index, image) in [(1, &attached), (4, &read)] {
            let content = last[index]["content"].to_string();
            assert!(content.contains(image), "message {index}: {content}");
            assert!(!content.contains("[File: "), "message {index}: {content}");
        }

        let stored = stored_entries(&pool, &agent.id).await;
        assert_eq!(stored.len(), 5);
        for (index, name) in [(0, "[File: attached.png ("), (3, "[File: read.png (")] {
            let row = stored[index].to_string();
            assert!(row.contains(name), "row {index}: {row}");
        }
        let text = json!(stored).to_string();
        assert!(!text.contains(&attached) && !text.contains(&read));
        let mut announced = stored;
        announced.remove(3);
        announced
            .iter_mut()
            .for_each(crate::prefix::media::show_by_name);
        let events = history_events(&tap);
        assert_eq!(events, announced, "tool media is not shown");
        let shown = events[0]["content"].as_array().unwrap();
        assert_eq!(
            shown[1..],
            [json!({"Text": "[File: attached.png (image/png)]"})]
        );
    }

    #[tokio::test]
    async fn media_stored_by_reference_is_sent_with_its_bytes() {
        let pool = test_support::pool().await;
        let done = (json!({"content": "done"}), Some("stop"));
        let (executor, agent, requests) = scripted_turn(&pool, vec![done]).await;
        let (_tx, mut rx) = watch::channel(None);
        let mut retry = RetryState::default();
        let github = crate::executor::github_auth::GithubAccess::Unavailable;
        let (messages, _, mut prefix) = executor
            .build_message_history(&agent, &[], Vec::new(), &github, &mut retry, &mut rx)
            .await
            .unwrap();
        let mut transcript = Transcript::new(messages).await;
        let image = ContentPart::from_binary_base64("image/png", "aGVsbG8=", None);
        let row = Row::new(ChatMessage::user(image), "self");
        executor
            .commit_row(&agent.id, &mut transcript, row)
            .await
            .unwrap();
        let held = serde_json::to_string(&transcript[1]).unwrap();
        assert!(held.contains("saturn-media:"), "{held}");
        executor
            .run_tool_loop(
                (&agent, None, None, None),
                &mut transcript,
                &mut rx,
                &github,
                &mut prefix,
                &mut retry,
            )
            .await
            .unwrap();
        let sent = requests.lock().unwrap()[0]["messages"][1].to_string();
        assert!(sent.contains("aGVsbG8="), "{sent}");
    }

    #[tokio::test]
    async fn a_call_that_needs_authorization_waits_only_with_its_stored_result() {
        let url = "https://mcp.example/mcp";
        for stored in [true, false] {
            let pool = test_support::pool().await;
            let connect = json!({"name": "board", "url": url,
                "oauth_guide": {"steps": ["Open the settings"]}});
            let rounds = vec![
                call("create_remote_mcp_integration", connect),
                (json!({"content": "done"}), Some("stop")),
            ];
            let (executor, agent, _) = scripted_turn(&pool, rounds).await;
            let config = json!({"kind": "mcp", "server_kind": "http", "server_target": url,
                "auth": "oauth", "status": "needs_authorization"});
            let config = config.to_string();
            let row = db::NewAttachedIntegration::by_agent("mcp", "board", &config, &agent.id);
            let integration = db::create_attached_integration(&pool, &row).await.unwrap();
            if !stored {
                sqlx::raw_sql(
                    "CREATE TRIGGER fail BEFORE INSERT ON agent_history
                     WHEN NEW.message_json LIKE '%ToolResponse%'
                     BEGIN SELECT RAISE(ABORT, 'fixture'); END",
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            let (_tx, rx) = watch::channel(None);
            let turn = executor.execute(agent.clone(), rx).await;
            assert_eq!(turn.is_ok(), stored, "{turn:?}");
            let waiting: Vec<(String, String)> =
                sqlx::query_as("SELECT integration_id, agent_id FROM mcp_authorization_waiters")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let expected = [(integration.id, agent.id)];
            assert_eq!(waiting, expected[..usize::from(stored)]);
        }
    }

    /// Every request text in order, whatever role carries it.
    fn sent(request: &Value) -> Vec<String> {
        let messages = request["messages"].as_array().unwrap().iter();
        messages.map(|m| m["content"].to_string()).collect()
    }

    #[tokio::test]
    async fn a_notice_queued_during_a_round_follows_its_results_in_both_histories() {
        let pool = test_support::pool().await;
        let rounds = vec![
            call("search_integrations", json!({})),
            (json!({"content": "done"}), Some("stop")),
        ];
        let (executor, agent, requests) = scripted_turn(&pool, rounds).await;
        // Queued by other tasks: before the turn, and as its tool call lands.
        sqlx::raw_sql(&format!(
            "INSERT INTO pending_notices (id, agent_id, kind, body, created_at)
             VALUES ('n1', '{0}', 'pin', 'early notice', 0);
             CREATE TRIGGER queue AFTER INSERT ON agent_history
             WHEN NEW.message_json LIKE '%ToolCall%' BEGIN
               INSERT INTO pending_notices (id, agent_id, kind, body, created_at)
               VALUES ('n2', '{0}', 'pin', 'late notice', 0); END;",
            agent.id
        ))
        .execute(&pool)
        .await
        .unwrap();
        let tap = test_support::tap(&executor.events, &agent.id).await;
        let (_tx, rx) = watch::channel(None);
        executor.execute(agent.clone(), rx).await.unwrap();

        let requests = std::mem::take(&mut *requests.lock().unwrap());
        let find = |request: usize, text: &str| {
            let sent = sent(&requests[request]);
            sent.iter().position(|content| content.contains(text))
        };
        assert_eq!(sent(&requests[0]).len(), 3, "prompt, notice, batch");
        assert_eq!(find(0, "early notice"), Some(1));
        assert_eq!(find(0, "late notice"), None);
        assert_eq!(find(1, "early notice"), Some(1));
        // The call at 3 and its result at 4 stay together.
        assert_eq!(find(1, "late notice"), Some(5));

        let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
        let roles: Vec<_> = history.iter().map(|row| row.role.clone()).collect();
        use genai::chat::ChatRole::{Assistant, System, Tool, User};
        assert_eq!(roles, [System, User, Assistant, Tool, System, Assistant]);
        assert_eq!(
            history_events(&tap),
            stored_entries(&pool, &agent.id).await,
            "a live client sees every row as a reload would"
        );
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pending_notices")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn operator_stop_mid_stream_saves_the_framing_and_drops_the_partial_reply() {
        let pool = test_support::pool().await;
        let partial = "partial reply ".repeat(8);
        let rounds = vec![(json!({ "content": partial }), None)];
        let (executor, agent, _) = scripted_turn(&pool, rounds).await;
        let tap = test_support::tap(&executor.events, &agent.id).await;
        let (tx, rx) = watch::channel(None);
        let stop_after_first_chunk = async {
            while test_support::payload(&tap.next().await)["type"] != "agent_stream_chunk" {}
            tx.send(Some(InterruptCause::OperatorStop)).unwrap();
        };
        let turn =
            async { tokio::join!(executor.execute(agent.clone(), rx), stop_after_first_chunk) };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), turn)
            .await
            .expect("the stop must end the open stream");
        result.unwrap();

        let mut events = test_support::queued(&tap);
        events.retain(|event| {
            event["type"] == "agent_stream_end" || event["type"] == "agent_interrupted"
        });
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["type"], "agent_stream_end");
        assert_eq!(events[1]["cause"], InterruptCause::OperatorStop.as_str());
        let history = db::get_history_messages(&pool, &agent.id).await.unwrap();
        let replies: Vec<_> = history
            .iter()
            .filter(|message| message.role == genai::chat::ChatRole::Assistant)
            .map(|message| message.content.first_text())
            .collect();
        assert_eq!(replies, [InterruptCause::OperatorStop.history_framing()]);
    }

    #[tokio::test]
    async fn reasoning_cut_by_a_priority_message_returns_only_to_its_host() {
        let pool = test_support::pool().await;
        let thought = "half a thought ".repeat(8);
        let cut = (json!({ "reasoning_content": thought }), None);
        let done = || (json!({"content": "done"}), Some("stop"));
        let rounds = vec![cut, done(), done()];
        let (mut executor, agent, requests) = scripted_turn(&pool, rounds).await;
        let model = "openai::deepseek-v4";
        executor.model = Arc::new(model.into());
        let serve_from = |host: &str| {
            let mut overrides = executor.models_overrides.write().unwrap();
            let entry = overrides.entry(model.into()).or_default();
            entry.endpoint = Some(format!("https://{host}/v1/"));
        };

        serve_from("gate.test");
        let tap = test_support::tap(&executor.events, &agent.id).await;
        let (tx, rx) = watch::channel(None);
        let barge_in = async {
            while test_support::payload(&tap.next().await)["type"] != "agent_reasoning_chunk" {}
            tx.send(Some(InterruptCause::PriorityMessage)).unwrap();
        };
        let turn = async { tokio::join!(executor.execute(agent.clone(), rx), barge_in) };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), turn)
            .await
            .expect("the message must end the open stream");
        result.unwrap();

        for (host, returned) in [("other.test", false), ("gate.test", true)] {
            serve_from(host);
            let next = db::NewMessage::new(&db::MessageSender::System, &agent.id, "next");
            db::create_message(&pool, next).await.unwrap();
            let (_tx, rx) = watch::channel(None);
            executor.execute(agent.clone(), rx).await.unwrap();
            let sent = requests.lock().unwrap().last().unwrap().to_string();
            assert_eq!(sent.contains(&thought), returned, "{host}: {sent}");
        }
    }

    #[tokio::test]
    async fn a_long_reply_cut_by_a_message_is_bounded_alike_for_every_host() {
        let pool = test_support::pool().await;
        let long = "word ".repeat(60_000);
        let cut = || (json!({"reasoning_content": "half", "content": long}), None);
        let done = || (json!({"content": "done"}), Some("stop"));
        let rounds = vec![cut(), cut(), done(), done()];
        let (mut executor, agent, requests) = scripted_turn(&pool, rounds).await;
        let dir = tempfile::tempdir().unwrap();
        executor.workspace_dir = Some(dir.path().into());
        let model = "openai::deepseek-v4";
        executor.model = Arc::new(model.into());
        let tap = test_support::tap(&executor.events, &agent.id).await;
        for (host, cut) in [
            ("gate.test", true),
            ("other.test", true),
            ("gate.test", false),
            ("other.test", false),
        ] {
            {
                let mut overrides = executor.models_overrides.write().unwrap();
                let entry = overrides.entry(model.into()).or_default();
                entry.endpoint = Some(format!("https://{host}/v1/"));
            }
            let next = db::NewMessage::new(&db::MessageSender::System, &agent.id, "next");
            db::create_message(&pool, next).await.unwrap();
            let (tx, rx) = watch::channel(None);
            let barge_in = async {
                if cut {
                    while test_support::payload(&tap.next().await)["type"] != "agent_stream_chunk" {
                    }
                    tx.send(Some(InterruptCause::PriorityMessage)).unwrap();
                }
            };
            let turn = async { tokio::join!(executor.execute(agent.clone(), rx), barge_in) };
            let turn = tokio::time::timeout(std::time::Duration::from_secs(30), turn);
            turn.await.expect("the turn must end").0.unwrap();
        }

        let rows = db::get_history_messages(&pool, &agent.id).await.unwrap();
        let replies = rows
            .iter()
            .filter(|row| row.content.contains_reasoning_content());
        let texts: Vec<_> = replies
            .map(|row| row.content.first_text().unwrap())
            .collect();
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[0], texts[1]);
        assert!(texts[0].contains("[Bounded context excerpt"));
        assert!(texts[0].len() < 60_000, "{}", texts[0].len());
        for request in &requests.lock().unwrap()[2..] {
            let replies = request["messages"].as_array().unwrap().iter();
            let replies = replies.filter(|row| row["content"] == *texts[0]);
            let thoughts: Vec<_> = replies
                .map(|row| row["reasoning_content"] == "half")
                .collect();
            assert_eq!(thoughts.len(), 2, "both hosts get the stored text");
            assert_ne!(thoughts[0], thoughts[1], "one of them is the host's own");
        }
    }
}

//! One tool round: run the reply's calls, then store and append their rows.
use super::TurnEnd;
use crate::ask_snapshot::Publisher;
use crate::context::{self, Transcript};
use crate::db::{self, Agent};
use crate::executor::llm_retry::latched_interrupt;
use crate::executor::message_builder::{self, build_tool_results_message};
use crate::executor::tool_approval_retry::{self, BlockedWrites, DeniedWrite};
use crate::executor::tool_artifacts::Target;
use crate::executor::turn_log::Row;
use crate::executor::utilities::{
    args_fingerprint, cap_tool_response, check_failed_call_cap, check_send_message_dup_cap,
    interrupted_tool_result_payload, record_tool_outcome, redact_tool_args, CUT_OFF_TOOL_ERROR,
    INCOMPLETE_TOOL_ERROR,
};
use crate::executor::{approval_gate, ExecutorContext, ExecutorError};
use crate::github_app::GithubAuth;
use crate::interrupt::InterruptCause;
use crate::prefix::Prefix;
use crate::tools::{self, tool_package, ToolContext, ToolResult};
use genai::chat::{ChatMessage, ContentPart, MessageContent, ToolCall, ToolResponse};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// An admitted dispatch either borrows the current model call or owns the
/// exact previously denied invocation claimed by this request.
enum ToolInvocation {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Protected(tools::protected_build::Build),
    Current(crate::approval::CallScope),
    Retry(DeniedWrite, tokio::time::Instant),
}

/// What a turn's tool rounds remember of the earlier ones.
#[derive(Default)]
pub(super) struct RoundMemory {
    shown_integrations: HashSet<String>,
    send_message_dup_counter: HashMap<String, u32>,
    failed_call_counter: HashMap<u64, u32>,
    blocked_writes: BlockedWrites,
}

/// A reply that asked for tools, with the turn it belongs to.
pub(super) struct ToolRound<'a> {
    pub(super) agent: &'a Agent,
    pub(super) approval_user: Option<&'a str>,
    pub(super) communication_reply: Option<&'a db::CommunicationReplyEvent>,
    pub(super) publisher: Option<&'a Publisher>,
    pub(super) github: Option<&'a GithubAuth>,
    pub(super) prefix: &'a Prefix,
    pub(super) tool_round: u32,
    pub(super) reply: ChatMessage,
    pub(super) calls: &'a [ToolCall],
    /// Original arguments of the calls that must not run, by call id.
    pub(super) cut_off: &'a HashMap<String, serde_json::Value>,
    /// The output limit ended the reply.
    pub(super) truncated: bool,
}

impl ExecutorContext {
    pub(super) async fn run_tool_round(
        &self,
        round: ToolRound<'_>,
        memory: &mut RoundMemory,
        messages: &mut Transcript,
        interrupt_rx: &mut watch::Receiver<Option<InterruptCause>>,
    ) -> Result<ControlFlow<TurnEnd>, ExecutorError> {
        let ToolRound {
            agent,
            approval_user,
            communication_reply,
            publisher,
            github,
            prefix,
            tool_round,
            reply,
            calls,
            cut_off,
            truncated,
        } = round;
        let RoundMemory {
            shown_integrations,
            send_message_dup_counter,
            failed_call_counter,
            blocked_writes,
        } = memory;
        // Tools whose task description is a label, not an argument.
        let labeled = &prefix.tools.labeled;
        let mut row = Row::new(reply, "self");
        row.meta.task_labels = tools::task_metadata::labels(calls, labeled);
        self.commit_row(&agent.id, messages, row).await?;
        // Approval judges a call against the conversation before this reply.
        let (reply, transcript) = messages.split_last().expect("the reply was just appended");

        // Integrations may change while the turn runs: calls to them read anew.
        let own = self.own_tools_for(&agent.id, prefix, calls).await;
        let none = (Vec::new(), HashMap::new());
        let (integrations, mcp_names) = match &own {
            Some(Ok(own)) => (&own.live.integrations, &own.live.mcp),
            _ => (&none.0, &none.1),
        };
        let tool_ctx = ToolContext {
            pool: &self.pool,
            agent_id: &agent.id,
            config: &self.tools_config,
            workspace: &self.workspace_config,
            limits: &self.limits_config,
            skills: &self.skills_config,
            mcp_config: &self.mcp_config,
            api: &self.api_config,
            events: &self.events,
            sandbox: &self.sandbox,
            protected_paths: &self.protected_paths,
            uploads_dir: &self.uploads_dir,
            injected_integrations: integrations,
            resolved_tiers: &self.resolved_tiers,
            workspace_dir: self.workspace_dir.as_deref(),
            shared_dir: self.shared_dir.as_deref(),
            github,
            github_config: &self.github_config,
            credential_key: &self.credential_key,
            mcp: &self.mcp,
            demos: self.demos.clone(),
            mcp_namespace_map: mcp_names,
            ephemeral_parent_id: agent.ephemeral_parent_id.as_deref(),
            is_skill_scout: agent.is_skill_scout,
            interrupt_map: &self.interrupt_map,
            sync_parked: &self.sync_parked,
            watcher_runtime: &self.watcher_runtime,
        };
        let mut tool_responses = Vec::new();
        let mut activity = tools::ToolActivity::default();
        // Read by tools and stored after their results, in one row.
        let mut media: Vec<ContentPart> = Vec::new();
        let mut tool_loop_interrupted = None;
        let mut mutated = false;
        let window = self.context_config.max_tokens.min(120_000);

        for call in calls {
            if let Some(cause) = latched_interrupt(interrupt_rx) {
                tool_loop_interrupted = Some((cause, tools::DispatchState::NotStarted));
                break;
            }

            let given = tools::task_metadata::arguments(
                &call.fn_arguments,
                labeled.contains(&call.fn_name),
            );
            let Target {
                name,
                args: dispatch_args,
                answer,
            } = Target::of(&prefix.tools.routes, own.as_ref(), &call.fn_name, &given);
            let name = name.as_str();
            mutated |= tools::spec(name).is_some_and(|spec| spec.mutates_integrations);
            debug!("Tool: {name} args: {}", redact_tool_args(&dispatch_args));

            let stubbed = cut_off.get(&call.call_id);
            let call_fp = args_fingerprint(name, stubbed.unwrap_or(&dispatch_args));
            let mut receipt = tools::Receipt {
                call_id: &call.call_id,
                ..Default::default()
            };
            let mut result = if truncated && stubbed.is_some() {
                ToolResult::Error(CUT_OFF_TOOL_ERROR.to_string())
            } else if let Some(err) = check_send_message_dup_cap(
                send_message_dup_counter,
                name,
                &dispatch_args,
                self.tools_config.max_same_target_send_messages_per_turn,
            ) {
                ToolResult::Error(err)
            } else if let Some(err) = check_failed_call_cap(
                failed_call_counter,
                call_fp,
                self.tools_config.failed_call_repeat_cap,
            ) {
                ToolResult::Error(err)
            } else if stubbed.is_some() {
                ToolResult::Error(INCOMPLETE_TOOL_ERROR.to_string())
            } else if let Some(answer) = answer {
                answer
            } else {
                let verdict = async {
                    if name == tool_approval_retry::TOOL {
                        let user = approval_user.ok_or_else(|| {
                            ToolResult::Error(
                                "Tool approval requires this turn's single originating human"
                                    .into(),
                            )
                        })?;
                        let claimed = blocked_writes
                            .claim(&dispatch_args)
                            .map_err(|error| ToolResult::Error(error.into()))?;
                        return self
                            .wait_for_write_approval(
                                agent, user, claimed, &tool_ctx, transcript, mcp_names,
                            )
                            .await
                            .map(|(write, expires)| ToolInvocation::Retry(write, expires))
                            .map_err(ToolResult::Error);
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let protected = if name == "bash" && tools::agent_ns::is_native() {
                        let judges = crate::approval::JudgeSource::default();
                        let gate = self.approval_ctx(agent, &judges, transcript, mcp_names);
                        Box::pin(tools::protected_build::prepare(
                            &gate,
                            &tool_ctx.config.bash,
                            tool_ctx.sandbox,
                            &dispatch_args,
                        ))
                        .await
                    } else {
                        None
                    };
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let protected = if let Some(build) = protected {
                        use crate::authorization::lineage;
                        let authority = lineage::snapshot(&self.pool, &agent.id).await;
                        if !crate::approval::restricted(authority.as_ref()) {
                            return Ok(ToolInvocation::Protected(build));
                        }
                        Some(build)
                    } else {
                        None
                    };
                    let candidate = if approval_user.is_some() {
                        DeniedWrite::capture(&tool_ctx, name, &dispatch_args).await
                    } else {
                        None
                    };
                    let (decision, scope) = Box::pin(self.judge_tool(
                        agent,
                        name,
                        &dispatch_args,
                        transcript,
                        mcp_names,
                        communication_reply,
                    ))
                    .await;
                    match decision {
                        crate::approval::Decision::Allow => {
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            if let Some(build) = protected {
                                return Ok(ToolInvocation::Protected(build));
                            }
                            Ok(ToolInvocation::Current(scope))
                        }
                        blocked => Err(ToolResult::Error(
                            blocked_writes.blocked(blocked, scope, candidate),
                        )),
                    }
                };
                let latch = interrupt_rx.clone();
                let activity = &mut activity;
                let dispatch_args_ref = &dispatch_args;
                let tool_ctx = &tool_ctx;
                let current = &mut receipt;
                let own = own.as_ref();
                let dispatch = move |invocation| async move {
                    if let Some(refusal) = self.refuse_detached(&agent.id, own, name).await {
                        return refusal;
                    }
                    current.state = tools::DispatchState::Unknown;
                    let retry;
                    let (name, args, approved, http, expires) = match invocation {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        ToolInvocation::Protected(build) => return build.run().await,
                        ToolInvocation::Current(scope) => {
                            (name, dispatch_args_ref, scope.file, scope.http, None)
                        }
                        ToolInvocation::Retry(write, expires) => {
                            retry = write;
                            (
                                retry.name,
                                &retry.args,
                                Some(tools::agent_fs::ApprovedTarget::RetryWrite(retry.pin)),
                                None,
                                Some(expires),
                            )
                        }
                    };
                    let run = Box::pin(tools::agent_fs::with_approved_target(
                        approved,
                        tools::execute_tool_with_activity(
                            tool_ctx,
                            name,
                            args,
                            Some(activity),
                            http.as_ref(),
                            current,
                        ),
                    ));
                    if let Some(expires) = expires {
                        let result = tools::agent_fs::with_retry_window(expires, latch, run).await;
                        if matches!(result, ToolResult::Success(_)) {
                            crate::approval::note_file_tool_write(&agent.id, name, args);
                        }
                        result
                    } else if name == "use_tool" {
                        let mut gate = self.approval_broker(agent, transcript, mcp_names);
                        gate.interrupt = Some(latch);
                        crate::approval::with_broker(gate, run).await
                    } else {
                        run.await
                    }
                };
                // An interrupt drops the tool future; a multi-write tool may
                // stay partially committed.
                match approval_gate::admit(interrupt_rx, verdict, dispatch).await {
                    approval_gate::Admitted::Done(r) => r,
                    approval_gate::Admitted::Interrupted(cause) => {
                        tool_loop_interrupted = Some((cause, receipt.state));
                        break;
                    }
                }
            };
            record_tool_outcome(
                failed_call_counter,
                call_fp,
                matches!(result, ToolResult::Error(_)),
            );
            let content = match &mut result {
                ToolResult::Success(v) => {
                    if matches!(receipt.state, tools::DispatchState::Shell(_))
                        || matches!(name, "shell_read" | "shell_write" | "shell_kill")
                    {
                        tools::shell_sessions::bound_preview(v, window / 4);
                    }
                    let s = v.to_string();
                    debug!("Tool result: {name} -> ok ({}B)", s.len());
                    s
                }
                ToolResult::SuccessWithBinary(v, parts) => {
                    // Reference the tool's real target, never a same-named
                    // file reconstructed under uploads_dir.
                    let path = v
                        .get("path")
                        .and_then(|p| p.as_str())
                        .or_else(|| v.get("filename").and_then(|p| p.as_str()))
                        .unwrap_or("unknown");
                    media.extend(message_builder::row_of_media(
                        parts.clone(),
                        self.media_target().await,
                        &self.uploads_dir,
                        &vec![path.to_string(); parts.len()],
                    ));
                    let s = v.to_string();
                    debug!(
                        "Tool result: {name} -> ok+binary ({}B, {} parts)",
                        s.len(),
                        parts.len()
                    );
                    s
                }
                ToolResult::Error(e) => {
                    warn!("Tool result: {name} -> ERROR: {e}");
                    let value = if let tools::DispatchState::Shell(session) = &receipt.state {
                        let mut value = session.snapshot();
                        value["error"] = serde_json::json!(e);
                        tools::shell_sessions::bound_preview(&mut value, window / 4);
                        value
                    } else {
                        serde_json::json!({"error":e})
                    };
                    value.to_string()
                }
            };

            let content = context::ingress::bound_text(&content, window, Some(self.archive()))?;
            let content = cap_tool_response(content, name);
            // Scene receipts can be paginated separately from their calls.
            let mut response = ToolResponse::new(call.call_id.clone(), content);
            if name == "publish_scene" {
                response.fn_name = Some(name.to_owned());
            }
            tool_responses.push(response);
            if let Some(view) = publisher {
                let media = (!media.is_empty())
                    .then(|| ChatMessage::user(MessageContent::from_parts(media.clone())));
                view.tools(reply, calls, &tool_responses, media);
            }
        }

        if let Some((cause, state)) = &tool_loop_interrupted {
            for (index, remaining) in calls[tool_responses.len()..].iter().enumerate() {
                let state = if index == 0 {
                    state
                } else {
                    &tools::DispatchState::NotStarted
                };
                let passed_on =
                    tool_package::passed_on(&remaining.fn_name, &remaining.fn_arguments);
                let name = passed_on.map_or(remaining.fn_name.as_str(), |(name, _)| name);
                if let Some(payload) = interrupted_tool_result_payload(name, *cause, state) {
                    tool_responses.push(ToolResponse::new(remaining.call_id.clone(), payload));
                }
            }
        }
        let mut row = Row::new(build_tool_results_message(tool_responses), "self");
        let mut waiters = HashSet::new();
        activity
            .awaiting_authorization
            .retain(|id| waiters.insert(id.clone()));
        activity
            .shown_integrations
            .extend(activity.awaiting_authorization.iter().cloned());
        activity
            .shown_integrations
            .retain(|id| shown_integrations.insert(id.clone()));
        row.meta.integration_ids = activity.shown_integrations;
        row.meta.awaiting_authorization = &activity.awaiting_authorization;
        self.commit_row(&agent.id, messages, row).await?;
        for id in &activity.awaiting_authorization {
            self.mcp.notify_authorization_waiters(id).await;
        }

        // Only after the tool_results save, so tool_use/result stay paired.
        if let Some((cause, _)) = tool_loop_interrupted {
            info!(agent_id = %agent.id, tool_round, cause = ?cause, "Tool execution interrupted");
            return self
                .interrupted(&agent.id, cause)
                .await
                .map(ControlFlow::Break);
        }

        // genai serializes binary parts only on user messages.
        if !media.is_empty() {
            let media = ChatMessage::user(MessageContent::from_parts(media));
            let mut row = Row::new(media, "self");
            row.quiet = true;
            self.commit_row(&agent.id, messages, row).await?;
        }
        self.commit_queued_notices(&agent.id, messages).await;
        if mutated {
            self.commit_tool_news(&agent.id, prefix, messages).await;
        }
        Ok(ControlFlow::Continue(()))
    }
}

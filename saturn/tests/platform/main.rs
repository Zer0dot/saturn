#[path = "../common/mod.rs"]
mod common;
// Shared with the approval_eval bin so its dataset guards run in normal CI.
#[allow(dead_code)]
#[path = "../../evals/approval/cases.rs"]
mod approval_eval_cases;

mod ask_exchange;
mod authorization;
mod codex_transport;
mod compaction_options;
mod compaction_support;
mod compaction_tail;
mod context_ingress;
mod conversation_activity;
mod destination_binding;
mod dispatcher_cap;
mod dispatcher_pause;
mod dispatcher_wakeups;
mod genai_error_catch;
mod history_seq_emit;
mod llm_reconnect;
mod mcp_supervisor;
mod mid_stream_subscription;
mod model_context_settings;
mod model_discovery;
mod model_ownership;
mod output_limit;
mod per_agent_model;
mod prefix;
mod reasoning_continuity;
mod redispatch_skip;
mod reminder_delivery;
mod scale_bench;
mod support;
mod system_prompt_notice;
mod tier_heal;
mod tier_settings;
mod timezone;
mod tool_approval;
mod tool_argument_stream;
mod tool_schemas;
mod turn_burst;
mod web_search_providers;

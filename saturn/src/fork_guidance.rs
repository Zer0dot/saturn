//! Central registry of the system messages Saturn injects around the
//! ephemeral-fork lifecycle, so the text lives in one place rather than being
//! duplicated (and manually "kept in sync") across the injection sites.
//!
//! - The creation-time **guidance markers** are appended as a `from_label='system'`
//!   row when a fork is born (kept out of the system prompt so the parent's
//!   prompt stays byte-identical for cache hits).
//! - The **continuation notice** is appended when a fork is promoted into a
//!   standalone persistent agent (`materialize_persistent_fork`): the fork's
//!   real history — including its creation marker — is preserved as provenance,
//!   and this notice supersedes the now-false "you will terminate" framing.

/// Injected by the `ask_agent` tool and the `POST /agents/{id}/ask` user path.
/// Identical text in both — the user path produces the same fork shape so the
/// model sees the same context regardless of who asked.
pub const ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

/// Injected by the scheduler when a schedule fires an ephemeral fork. Distinct
/// wording from `ASK_FORK_GUIDANCE` because the dispatch contract differs (a
/// scheduled trigger, not an asker's question).
pub const SCHEDULE_FORK_GUIDANCE: &str = "You are an ephemeral schedule fork. \
    You will process one scheduled trigger and then terminate. Resolve your \
    spawn callback via `send_message(callback_id=<id>, message=<summary>)` \
    when your work is complete — the summary lands on the SSE wire and the \
    visualizer for operator visibility. Any agents you spawn cascade-terminate \
    with you.";

/// Appended as the final `from_label='system'` history row when an ephemeral
/// fork is materialized into a standalone persistent agent. The fork's own
/// guidance marker stays in the inherited history as provenance; this notice
/// corrects the stale "you will terminate" framing so the model knows it is now
/// a full agent.
pub const CONTINUATION_NOTICE: &str = "You began as an ephemeral fork — a one-turn agent created to answer a single question. You have now been promoted to a standalone, persistent agent. You will NOT terminate after your next reply: continue this conversation normally, with your full toolset available. Any earlier instruction that you are ephemeral or about to terminate no longer applies.";

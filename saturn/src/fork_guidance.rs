//! Central registry of system messages Saturn injects around the ephemeral-fork
//! lifecycle, kept in one place instead of duplicated across injection sites.
//! Guidance markers land as a `from_label='system'` history row (kept out of
//! the system prompt so the parent's prompt stays byte-identical for cache
//! hits); the continuation notice supersedes the stale "will terminate" framing
//! when a fork is promoted to a persistent agent.

/// Injected by `ask_agent` and `POST /agents/{id}/ask`; identical text so the
/// model sees the same context regardless of who asked.
pub const ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question via callback. Answer directly from what you know. You will terminate after responding; any agents you spawn cascade-terminate with you. Only spawn or ask helpers if you genuinely can't answer alone.";

/// Injected when a schedule fires an ephemeral fork; wording differs from
/// `ASK_FORK_GUIDANCE` since it's a trigger, not an asker's question.
pub const SCHEDULE_FORK_GUIDANCE: &str = "You are an ephemeral schedule fork. \
    You will process one scheduled trigger and then terminate. Resolve your \
    spawn callback via `send_message(callback_id=<id>, message=<summary>)` \
    when your work is complete — the summary lands on the SSE wire and the \
    visualizer for operator visibility. Any agents you spawn cascade-terminate \
    with you.";

/// Injected when a watcher fires an ephemeral fork; same shape as
/// `SCHEDULE_FORK_GUIDANCE` with watcher framing.
pub const WATCHER_FORK_GUIDANCE: &str = "You are an ephemeral watcher fork. \
    You will process one watcher fire and then terminate. Resolve your \
    spawn callback via `send_message(callback_id=<id>, message=<summary>)` \
    when your work is complete — the summary lands on the SSE wire and the \
    visualizer for operator visibility. Any agents you spawn cascade-terminate \
    with you.";

/// Final `from_label='system'` row appended when a fork is materialized
/// into a persistent agent. Corrects the stale "you will terminate" framing;
/// the fork's original guidance marker stays in history as provenance.
pub const CONTINUATION_NOTICE: &str = "You began as an ephemeral fork — a one-turn agent created to answer a single question. You have now been promoted to a standalone, persistent agent. You will NOT terminate after your next reply: continue this conversation normally, with your full toolset available. Any earlier instruction that you are ephemeral or about to terminate no longer applies.";

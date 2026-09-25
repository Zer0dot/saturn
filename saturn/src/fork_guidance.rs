//! Central registry of system messages Saturn injects around the ephemeral-fork
//! lifecycle, kept in one place instead of duplicated across injection sites.
//! Notices land as a `from_label='system'` history row (kept out of the system
//! prompt so the parent's prompt stays byte-identical for cache hits).
//!
//! A fork answers with its ordinary output: the executor delivers whatever it
//! said back to the asker. Nothing here may teach it to answer via a tool.

/// Injected by `ask_agent` and `POST /agents/{id}/ask`; identical text so the
/// model sees the same context regardless of who asked.
pub const ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question. Whatever you write in reply IS the answer — it goes back to the asker when your turn ends, and then you terminate. So write the answer itself as your response: do NOT send_message it to them, and do NOT reply with a note about having sent it. This overrides any standing rule that your text output is only for canvas viewers. An empty turn answers them with nothing. Answer directly from what you know; any agents you spawn cascade-terminate with you, so only delegate if you genuinely can't answer alone.";

/// Injected when a schedule fires an ephemeral fork; wording differs from
/// `ASK_FORK_GUIDANCE` since it's a trigger, not an asker's question.
pub const SCHEDULE_FORK_GUIDANCE: &str = "You are an ephemeral schedule fork. \
    Process this one scheduled trigger, then close with a short summary of \
    what you did — that summary lands on the SSE wire and the visualizer for \
    operator visibility, and then you terminate. Any agents you spawn \
    cascade-terminate with you.";

/// Injected when a watcher fires an ephemeral fork; same shape as
/// `SCHEDULE_FORK_GUIDANCE` with watcher framing.
pub const WATCHER_FORK_GUIDANCE: &str = "You are an ephemeral watcher fork. \
    Process this one watcher fire, then close with a short summary of what you \
    did — that summary lands on the SSE wire and the visualizer for operator \
    visibility, and then you terminate. Any agents you spawn cascade-terminate \
    with you.";

/// One-turn sentence inside the skill-fork seed. Promotion strips just this,
/// keeping the procedure the seed exists to carry.
pub const SKILL_SEED_EPHEMERAL_LINE: &str = "You are an ephemeral fork executing a skill. Follow the procedure below, then close with your final result — that reply is what the caller receives, and you terminate after it. Any agents you spawn cascade-terminate with you.";

/// One-turn sentence inside the skill-scout brief; stripped like
/// `SKILL_SEED_EPHEMERAL_LINE`.
pub const SCOUT_BRIEF_EPHEMERAL_LINE: &str = "When done (even if you changed nothing), close with one concise status line to fulfill this review. The system never uses that prose as the parent-visible record: it writes a receipt for each successful committed action, and stays silent when none occur. You terminate after that.";

/// Stable openings of the fork notices. Promotion matches these rather than
/// the full text, so a row an older binary wrote still drops after a reword;
/// a test pins each notice to its prefix.
pub const FORK_GUIDANCE_PREFIXES: [&str; 3] = [
    "You are an ephemeral fork answering one question",
    "You are an ephemeral schedule fork",
    "You are an ephemeral watcher fork",
];

/// Final `from_label='system'` row appended when a fork is materialized into a
/// persistent agent, naming the source it forked from. The fork's own notice
/// row is dropped in the same copy, so nothing contradicts this.
pub fn continuation_notice(source_title: Option<&str>) -> String {
    let origin = match source_title {
        Some(t) => format!("an ephemeral fork of '{t}'"),
        None => "an ephemeral fork".to_string(),
    };
    format!(
        "You began as {origin} — a one-turn agent created to answer a single question — and you \
         have now been promoted to a standalone, persistent agent with your own history and full \
         toolset. The exchange above is an ordinary conversation now; anything still open in it \
         is simply yours to take up. You will NOT terminate after your next reply, and your \
         replies no longer go anywhere but your own history."
    )
}

/// Final `from_label='system'` row appended when a persistent agent is
/// duplicated; the only row distinguishing the copy from its source.
/// Duplication requires a live source, so the title is always known.
pub fn duplicate_notice(source_title: &str) -> String {
    format!(
        "You are a persistent fork of '{source_title}', created by duplication. The history \
         above was copied at that moment; you now diverge. Your workspace starts empty."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fork answers with its output. A notice may name `send_message` only
    /// to forbid it — never as the way to answer, and never with a callback.
    #[test]
    fn no_notice_teaches_a_tool_based_answer() {
        for notice in [
            ASK_FORK_GUIDANCE,
            SCHEDULE_FORK_GUIDANCE,
            WATCHER_FORK_GUIDANCE,
        ] {
            assert!(
                !notice.contains("callback"),
                "a fork answers with its output; nothing may mention callbacks: {notice}"
            );
            for (idx, _) in notice.match_indices("send_message") {
                let lead = &notice[..idx];
                assert!(
                    lead.ends_with("do NOT ") || lead.ends_with("not "),
                    "send_message may only appear as a prohibition: {notice}"
                );
            }
        }
    }

    #[test]
    fn every_notice_starts_with_its_match_prefix() {
        let notices = [
            ASK_FORK_GUIDANCE,
            SCHEDULE_FORK_GUIDANCE,
            WATCHER_FORK_GUIDANCE,
        ];
        for (text, prefix) in notices.iter().zip(FORK_GUIDANCE_PREFIXES) {
            assert!(
                text.starts_with(prefix),
                "notice must keep the prefix promotion matches on: {prefix}"
            );
        }
    }

    #[test]
    fn duplicate_notice_names_the_source_and_fits_the_pill() {
        let notice = duplicate_notice("Cartographer");
        assert!(notice.starts_with("You are a persistent fork of 'Cartographer'"));
        // Client system-pill preview truncates at 240 chars; even a max-length
        // (64-char) title must leave the notice fully visible.
        let worst = duplicate_notice(&"x".repeat(crate::db::MAX_AGENT_TITLE_LEN));
        assert!(worst.chars().count() <= 240, "notice too long: {worst}");
    }

    #[test]
    fn continuation_notice_names_the_source_when_known() {
        let named = continuation_notice(Some("Cartographer"));
        assert!(named.contains("an ephemeral fork of 'Cartographer'"));

        // Hard-deleted source: the notice still reads as a sentence.
        let anonymous = continuation_notice(None);
        assert!(anonymous.starts_with("You began as an ephemeral fork — "));
        assert!(!anonymous.contains("''"), "no empty quotes when unnamed");
        for notice in [named, anonymous] {
            assert!(notice.contains("promoted to a standalone, persistent agent"));
        }
    }
}

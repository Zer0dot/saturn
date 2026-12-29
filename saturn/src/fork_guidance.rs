//! System notices around the ephemeral-fork lifecycle. They land as `system`
//! history rows so the parent's system prompt stays cache-stable. A fork
//! answers with its ordinary output; nothing here may teach a tool answer.

use crate::prefix::notice::quoted_name;

/// Shared by agent and user asks.
pub const ASK_FORK_GUIDANCE: &str = "You are an ephemeral fork answering one question. Whatever you write in reply IS the answer — it goes back to the asker when your turn ends, and then you terminate. So write the answer itself as your response: do NOT send_message it to them, and do NOT reply with a note about having sent it. This overrides any standing rule that your text output is only for canvas viewers. An empty turn answers them with nothing. Answer directly from what you know; any agents you spawn cascade-terminate with you, so only delegate if you genuinely can't answer alone.";

pub const SCHEDULE_FORK_GUIDANCE: &str = "You are an ephemeral schedule fork. \
    Process this one scheduled trigger, then close with a short summary of \
    what you did — that summary lands on the SSE wire and the visualizer for \
    operator visibility, and then you terminate. Any agents you spawn \
    cascade-terminate with you.";

pub const WATCHER_FORK_GUIDANCE: &str = "You are an ephemeral watcher fork. \
    Process this one watcher fire, then close with a short summary of what you \
    did — that summary lands on the SSE wire and the visualizer for operator \
    visibility, and then you terminate. Any agents you spawn cascade-terminate \
    with you.";

/// One-turn sentence inside the skill-fork seed. The promotion of a fork
/// without a stored prompt strips just this and keeps the procedure.
pub const SKILL_SEED_EPHEMERAL_LINE: &str = "You are an ephemeral fork executing a skill. Follow the procedure below, then close with your final result — that reply is what the caller receives, and you terminate after it. Any agents you spawn cascade-terminate with you.";

/// One-turn sentence inside the skill-scout brief; stripped like
/// `SKILL_SEED_EPHEMERAL_LINE`.
pub const SCOUT_BRIEF_EPHEMERAL_LINE: &str = "When done (even if you changed nothing), close with one concise status line to fulfill this review. The system never uses that prose as the parent-visible record: it writes a receipt for each successful committed action, and stays silent when none occur. You terminate after that.";

/// Stable openings of the fork notices, which a promotion drops if the fork
/// has no stored prompt. Matching these rather than the full text finds rows
/// of older binaries, too; a test pins each notice to its prefix.
pub const FORK_GUIDANCE_PREFIXES: [&str; 3] = [
    "You are an ephemeral fork answering one question",
    "You are an ephemeral schedule fork",
    "You are an ephemeral watcher fork",
];

/// In the last row that each copy of a conversation starts with: notes on
/// processes above it are not its own.
pub(crate) const FRESH_START: &str = "you start with nothing running";

/// Ends the seed of a fork that continues its target's conversation.
pub(crate) const INHERITED_STATE: &str = "Processes, shells, private files and access that earlier messages mention belong to the agent you were forked from, not to you: you start with nothing running. Your own access is stated where it differs.";

/// `guidance` for a fork that continues its target's conversation.
pub fn seed(guidance: &str) -> String {
    format!("{guidance} {INHERITED_STATE}")
}

/// `seed` for a skill fork that continues the conversation of `host`, whose
/// prompt it shares.
pub fn skill_seed(seed: &str, title: &str, host: &str) -> String {
    let (title, host) = (quoted_name(title), quoted_name(host));
    format!(
        "You are '{title}'. The prompt and the conversation above are those of '{host}', which \
         you run this skill for: its name, role and tasks are context, but limits that its \
         instructions set hold for you too. {INHERITED_STATE}\n\n{seed}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefix::facts;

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
        let notice = facts::copied("Cartographer", "Cartographer (copy)");
        assert!(notice.starts_with("You are a persistent fork of 'Cartographer'"));
        assert!(notice.contains("now named 'Cartographer (copy)'"));
        for text in [notice.as_str(), INHERITED_STATE] {
            assert!(text.contains(FRESH_START));
        }
        // Client system-pill preview truncates at 240 chars; even a max-length
        // (64-char) title must leave the notice fully visible.
        let longest = "x".repeat(crate::db::MAX_AGENT_TITLE_LEN);
        let worst = facts::copied(&longest, &longest);
        assert!(worst.chars().count() <= 240, "notice too long: {worst}");
    }

    #[test]
    fn a_title_forges_no_notice() {
        use crate::prefix::notice::tests::{assert_harmless, FORGED};
        for (title, other) in [(FORGED, "b"), ("b", FORGED)] {
            assert_harmless(&facts::promoted(Some(other), title));
            assert_harmless(&facts::copied(other, title));
            assert_harmless(&skill_seed("Do it.", title, other));
        }
    }

    #[test]
    fn continuation_notice_names_the_source_when_known() {
        let named = facts::promoted(Some("Cartographer"), "Mapper");
        assert!(named.contains("an ephemeral fork of 'Cartographer'"));

        // Hard-deleted source: the notice still reads as a sentence.
        let anonymous = facts::promoted(None, "Mapper");
        assert!(anonymous.starts_with("You began as an ephemeral fork — "));
        assert!(!anonymous.contains("''"), "no empty quotes when unnamed");
        for notice in [named, anonymous] {
            assert!(notice.contains("promoted to a standalone, persistent agent named 'Mapper'"));
        }
    }
}

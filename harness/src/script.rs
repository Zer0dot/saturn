//! Mock-LLM scripts: an ordered list of replies, optionally guarded by
//! regexes over the system prompt and the last user message.

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    pub text: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub name: String,
    /// Passed through verbatim as the call's `arguments` string.
    #[serde(default = "empty_object")]
    pub arguments: String,
}

fn empty_object() -> String {
    "{}".to_string()
}

/// A reply must actually say something, and its arguments must be JSON —
/// both only ever surface as a confusing runtime turn otherwise.
fn validate_reply(r: &Reply, what: &str) -> Result<()> {
    let has_text = r.text.as_ref().is_some_and(|t| !t.trim().is_empty());
    if !has_text && r.tool_calls.is_empty() {
        bail!("{what}: needs non-empty `text`, `tool_calls`, or both");
    }
    for tc in &r.tool_calls {
        serde_json::from_str::<serde_json::Value>(&tc.arguments)
            .with_context(|| format!("{what}: tool_calls.{} arguments are not JSON", tc.name))?;
    }
    Ok(())
}

// Spelled out, not `#[serde(flatten)]`: serde drops `deny_unknown_fields`
// on any struct that flattens, so a mistyped key would parse silently.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawTurn {
    match_user: Option<String>,
    match_system: Option<String>,
    /// Never consumed, so this turn can answer any number of times.
    #[serde(default)]
    repeat: bool,
    text: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawScript {
    #[serde(default)]
    turn: Vec<RawTurn>,
    #[serde(default)]
    default: Option<Reply>,
}

struct CompiledTurn {
    user: Option<Regex>,
    system: Option<Regex>,
    repeat: bool,
    reply: Reply,
    consumed: bool,
}

/// A loaded script plus its consumption state. Turns are matched in file
/// order; the first unconsumed turn whose guards pass wins.
///
/// One pool serves the whole canvas: consumption is shared across agents, so
/// two concurrent agents matching the same turn resolve by arrival order.
/// Guard per-agent turns with `match_system` (or `repeat`) to stay
/// deterministic under concurrency.
pub struct Script {
    turns: Vec<CompiledTurn>,
    default: Reply,
}

impl Script {
    pub fn parse(src: &str) -> Result<Self> {
        let raw: RawScript = toml::from_str(src).context("script is not valid TOML")?;
        let mut turns = Vec::with_capacity(raw.turn.len());
        for (i, t) in raw.turn.into_iter().enumerate() {
            let n = i + 1;
            let reply = Reply {
                text: t.text,
                tool_calls: t.tool_calls,
            };
            validate_reply(&reply, &format!("turn {n}"))?;
            let compile = |p: Option<String>, which: &str| -> Result<Option<Regex>> {
                p.map(|p| {
                    // Prompts are multi-line, so `^`/`$` anchor per line. `.`
                    // deliberately stops at a newline; use `(?s)` to cross one.
                    regex::RegexBuilder::new(&p)
                        .multi_line(true)
                        .build()
                        .with_context(|| format!("turn {n}: bad {which} regex {p:?}"))
                })
                .transpose()
            };
            turns.push(CompiledTurn {
                user: compile(t.match_user, "match_user")?,
                system: compile(t.match_system, "match_system")?,
                repeat: t.repeat,
                reply,
                consumed: false,
            });
        }
        let default = match raw.default {
            // `[default]` answers as often as the script falls through, so it
            // gets the same shape checks a turn does.
            Some(d) => {
                validate_reply(&d, "[default]")?;
                d
            }
            None => Reply {
                text: Some("Done.".to_string()),
                tool_calls: Vec::new(),
            },
        };
        Ok(Self { turns, default })
    }

    pub fn load(path: &std::path::Path) -> Result<Self> {
        let src = std::fs::read_to_string(path)
            .with_context(|| format!("reading script {}", path.display()))?;
        Self::parse(&src)
    }

    pub fn len(&self) -> usize {
        self.turns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    /// Pick (and consume) the next matching reply, falling back to `default`.
    pub fn next_reply(&mut self, system: &str, last_user: &str) -> Reply {
        for turn in self.turns.iter_mut() {
            if turn.consumed {
                continue;
            }
            if turn.user.as_ref().is_some_and(|r| !r.is_match(last_user)) {
                continue;
            }
            if turn.system.as_ref().is_some_and(|r| !r.is_match(system)) {
                continue;
            }
            if !turn.repeat {
                turn.consumed = true;
            }
            return turn.reply.clone();
        }
        self.default.clone()
    }

    /// Forget consumption state so a fresh scenario replays from turn 0.
    pub fn reset(&mut self) {
        for turn in self.turns.iter_mut() {
            turn.consumed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unguarded_turns_are_consumed_in_order_then_fall_through_to_default() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            text = "first"
            [[turn]]
            text = "second"
            [default]
            text = "fallback"
            "#,
        )
        .unwrap();
        assert_eq!(s.next_reply("", "").text.unwrap(), "first");
        assert_eq!(s.next_reply("", "").text.unwrap(), "second");
        assert_eq!(s.next_reply("", "").text.unwrap(), "fallback");
    }

    #[test]
    fn user_guard_skips_non_matching_turns_without_consuming_them() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            match_user = "deploy"
            text = "deploying"
            [[turn]]
            match_user = "hello"
            text = "hi"
            "#,
        )
        .unwrap();
        assert_eq!(s.next_reply("", "say hello").text.unwrap(), "hi");
        // The skipped `deploy` turn survives for a later message.
        assert_eq!(s.next_reply("", "please deploy").text.unwrap(), "deploying");
    }

    #[test]
    fn system_guard_routes_by_agent_role() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            match_system = "researcher"
            text = "researching"
            repeat = true
            [[turn]]
            match_system = "writer"
            text = "writing"
            repeat = true
            "#,
        )
        .unwrap();
        assert_eq!(
            s.next_reply("you are a writer", "go").text.unwrap(),
            "writing"
        );
        assert_eq!(
            s.next_reply("you are a researcher", "go").text.unwrap(),
            "researching"
        );
    }

    #[test]
    fn repeat_turns_are_never_consumed() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            repeat = true
            text = "always"
            [default]
            text = "never reached"
            "#,
        )
        .unwrap();
        for _ in 0..3 {
            assert_eq!(s.next_reply("", "").text.unwrap(), "always");
        }
    }

    #[test]
    fn reset_replays_the_script_from_the_start() {
        let mut s = Script::parse("[[turn]]\ntext = \"one\"").unwrap();
        assert_eq!(s.next_reply("", "").text.unwrap(), "one");
        assert_eq!(s.next_reply("", "").text.unwrap(), "Done.");
        s.reset();
        assert_eq!(s.next_reply("", "").text.unwrap(), "one");
    }

    #[test]
    fn tool_calls_default_to_empty_json_arguments() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            [[turn.tool_calls]]
            name = "list_pending_callbacks"
            "#,
        )
        .unwrap();
        let r = s.next_reply("", "");
        assert!(r.text.is_none());
        assert_eq!(r.tool_calls.len(), 1);
        assert_eq!(r.tool_calls[0].name, "list_pending_callbacks");
        assert_eq!(r.tool_calls[0].arguments, "{}");
    }

    #[test]
    fn a_bad_regex_fails_at_load_not_at_request_time() {
        let err = err_of(Script::parse("[[turn]]\nmatch_user = \"a(\"\ntext = \"x\""));
        assert!(err.contains("match_user"), "got {err}");
    }

    #[test]
    fn unknown_keys_are_rejected_so_typos_do_not_silently_no_op() {
        assert!(Script::parse("[[turn]]\ntxet = \"typo\"").is_err());
    }

    #[test]
    fn a_turn_with_no_reply_at_all_is_rejected() {
        let err = err_of(Script::parse("[[turn]]\nmatch_user = \"x\""));
        assert!(err.contains("turn 1"), "got {err}");
    }

    #[test]
    fn non_json_tool_arguments_fail_at_load() {
        let err = err_of(Script::parse(
            "[[turn]]\n[[turn.tool_calls]]\nname = \"bash\"\narguments = \"ls\"",
        ));
        assert!(
            err.contains("not JSON") && err.contains("bash"),
            "got {err}"
        );
    }

    /// Guards run over the whole multi-line envelope, so `^`/`$` anchor per
    /// line; `.` stops at a newline unless the pattern opts in with `(?s)`.
    #[test]
    fn guards_anchor_per_line_and_dots_stay_within_one() {
        let envelope = "From: harness (human user)\nType: Standard\n\nplease deploy";
        let mut s = Script::parse(
            r#"
            [[turn]]
            match_user = "^please deploy$"
            text = "anchored"
            [[turn]]
            match_user = "(?s)Standard.*deploy"
            text = "opted into crossing lines"
            "#,
        )
        .unwrap();
        assert_eq!(s.next_reply("", envelope).text.unwrap(), "anchored");
        assert_eq!(
            s.next_reply("", envelope).text.unwrap(),
            "opted into crossing lines"
        );
    }

    /// Without `(?s)` a greedy `.*` must not reach past its line — otherwise
    /// a header-shaped guard silently matches nearly every message.
    #[test]
    fn a_dot_star_guard_does_not_reach_past_its_line() {
        let envelope = "From: harness\nType: Standard\n\nplease deploy";
        let mut s =
            Script::parse("[[turn]]\nmatch_user = \"^Type: .+deploy$\"\ntext = \"x\"").unwrap();
        assert_eq!(s.next_reply("", envelope).text.unwrap(), "Done.");
    }

    #[test]
    fn the_default_reply_is_validated_like_a_turn() {
        let err = err_of(Script::parse("[default]\ntext = \"\""));
        assert!(err.contains("[default]"), "got {err}");
        let err = err_of(Script::parse(
            "[default]\n[[default.tool_calls]]\nname = \"bash\"\narguments = \"ls\"",
        ));
        assert!(err.contains("not JSON"), "got {err}");
    }

    #[test]
    fn whitespace_only_text_does_not_count_as_a_reply() {
        assert!(Script::parse("[[turn]]\ntext = \"   \"").is_err());
    }

    /// The turn pool is canvas-wide, so an unguarded turn is claimed by
    /// whichever agent asks first — the reason per-agent lines need guards.
    #[test]
    fn consumption_is_shared_across_agents_not_per_agent() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            text = "claimed once"
            [default]
            text = "fallback"
            "#,
        )
        .unwrap();
        assert_eq!(
            s.next_reply("agent one", "go").text.unwrap(),
            "claimed once"
        );
        assert_eq!(s.next_reply("agent two", "go").text.unwrap(), "fallback");
    }

    fn err_of(r: Result<Script>) -> String {
        match r {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("expected an error"),
        }
    }
}

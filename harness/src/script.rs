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

/// What the mock does for one request: answer, or fail like a provider.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Reply(Reply),
    /// Non-2xx response, for driving retry/backoff/`reconnecting`/`errored`.
    Error {
        status: u16,
        body: String,
    },
}

impl Outcome {
    /// The reply, or `None` when this turn was scripted to fail.
    pub fn reply(&self) -> Option<&Reply> {
        match self {
            Outcome::Reply(r) => Some(r),
            Outcome::Error { .. } => None,
        }
    }
}

/// Default error body. Saturn classifies on status alone, so this is for the
/// human reading the record, not for the client.
fn default_error_body(status: u16) -> String {
    serde_json::json!({
        "error": { "message": format!("scripted {status}"), "type": "scripted_error" }
    })
    .to_string()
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

/// `n` common words, each one cl100k token once joined by single spaces.
pub fn synthetic_text(n: usize) -> String {
    const WORDS: [&str; 10] = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    ];
    WORDS
        .into_iter()
        .cycle()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A `bash` call printing exactly `bytes` bytes, newline included. Plain
/// `echo` words, so the runtime's default approval rules allow it unjudged.
fn echo_call(bytes: usize) -> ToolCall {
    let text: String = (1..bytes)
        .map(|i| {
            if i % 100 == 0 && i + 1 < bytes {
                ' '
            } else {
                'x'
            }
        })
        .collect();
    ToolCall {
        name: "bash".to_string(),
        arguments: serde_json::json!({ "command": format!("echo {text}") }).to_string(),
    }
}

/// Build one outcome from a turn's raw fields. `status` and reply content are
/// mutually exclusive — a turn that set both would silently discard one.
fn build_outcome(turn: RawTurn, what: &str) -> Result<Outcome> {
    let mut reply = Reply {
        text: turn.text,
        tool_calls: turn.tool_calls,
    };
    if let Some(tokens) = turn.reply_tokens {
        if reply.text.replace(synthetic_text(tokens)).is_some() {
            bail!("{what}: `reply_tokens` cannot be combined with `text`");
        }
    }
    reply.tool_calls.extend(turn.output_bytes.map(echo_call));
    match turn.status {
        Some(s) => {
            if reply.text.is_some() || !reply.tool_calls.is_empty() {
                bail!("{what}: `status` cannot be combined with `text`/`tool_calls`");
            }
            // 4xx/5xx only: a 2xx isn't a failure at all (it would ship the
            // error body as a reply), and hyper rewrites 1xx to 500.
            if !(400..=599).contains(&s) {
                bail!("{what}: status {s} must be 4xx or 5xx to fail a request");
            }
            Ok(Outcome::Error {
                status: s,
                body: turn.body.unwrap_or_else(|| default_error_body(s)),
            })
        }
        None => {
            if turn.body.is_some() {
                bail!("{what}: `body` only applies alongside `status`");
            }
            validate_reply(&reply, what)?;
            Ok(Outcome::Reply(reply))
        }
    }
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
    /// Synthetic text of this many tokens, in place of `text`.
    reply_tokens: Option<usize>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    /// Adds a `bash` call that prints this many bytes.
    output_bytes: Option<usize>,
    /// Fail the request with this HTTP status instead of answering.
    status: Option<u16>,
    body: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawScript {
    tool_rounds: Option<usize>,
    #[serde(default)]
    turn: Vec<RawTurn>,
    /// A turn without guards, so an exhausted script can fail every later
    /// request, not just answer.
    default: Option<RawTurn>,
}

struct CompiledTurn {
    user: Option<Regex>,
    system: Option<Regex>,
    repeat: bool,
    outcome: Outcome,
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
    default: Outcome,
    /// Once a conversation's tool loop has this many finished rounds, replies
    /// drop their tool calls. Counted per request, never consumed.
    pub tool_rounds: Option<usize>,
}

impl Script {
    pub fn parse(src: &str) -> Result<Self> {
        let raw: RawScript = toml::from_str(src).context("script is not valid TOML")?;
        let mut turns = Vec::with_capacity(raw.turn.len());
        for (i, turn) in raw.turn.into_iter().enumerate() {
            let what = format!("turn {}", i + 1);
            let compile = |p: Option<&str>, which: &str| -> Result<Option<Regex>> {
                p.map(|p| {
                    // Prompts are multi-line, so `^`/`$` anchor per line. `.`
                    // deliberately stops at a newline; use `(?s)` to cross one.
                    regex::RegexBuilder::new(p)
                        .multi_line(true)
                        .build()
                        .with_context(|| format!("{what}: bad {which} regex {p:?}"))
                })
                .transpose()
            };
            turns.push(CompiledTurn {
                user: compile(turn.match_user.as_deref(), "match_user")?,
                system: compile(turn.match_system.as_deref(), "match_system")?,
                repeat: turn.repeat,
                outcome: build_outcome(turn, &what)?,
                consumed: false,
            });
        }
        let default = match raw.default {
            Some(d) if d.match_user.is_some() || d.match_system.is_some() || d.repeat => {
                bail!("[default] answers unconditionally; it takes no guards or `repeat`")
            }
            // `[default]` answers as often as the script falls through, so it
            // gets the same shape checks a turn does.
            Some(d) => build_outcome(d, "[default]")?,
            None => Outcome::Reply(Reply {
                text: Some("Done.".to_string()),
                tool_calls: Vec::new(),
            }),
        };
        Ok(Self {
            turns,
            default,
            tool_rounds: raw.tool_rounds,
        })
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

    /// Pick (and consume) the next matching outcome, falling back to `default`.
    pub fn next_outcome(&mut self, system: &str, last_user: &str) -> Outcome {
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
            return turn.outcome.clone();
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

    impl Script {
        /// Reply-only shim: most cases assert on the answer, and unwrapping
        /// the enum at every call site would bury what they're testing.
        fn next_reply(&mut self, system: &str, last_user: &str) -> Reply {
            match self.next_outcome(system, last_user) {
                Outcome::Reply(r) => r,
                Outcome::Error { status, .. } => {
                    panic!("expected a reply, got scripted status {status}")
                }
            }
        }
    }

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

    #[test]
    fn a_status_turn_fails_the_request_with_a_provider_shaped_body() {
        let mut s = Script::parse("[[turn]]\nstatus = 429").unwrap();
        match s.next_outcome("", "") {
            Outcome::Error { status, body } => {
                assert_eq!(status, 429);
                let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["error"]["type"], "scripted_error");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn a_custom_error_body_is_passed_through_verbatim() {
        let mut s = Script::parse(
            "[[turn]]\nstatus = 400\nbody = '{\"error\":{\"message\":\"wrong_api_format\"}}'",
        )
        .unwrap();
        let Outcome::Error { body, .. } = s.next_outcome("", "") else {
            panic!("expected an error");
        };
        assert!(body.contains("wrong_api_format"));
    }

    #[test]
    fn status_and_reply_content_cannot_be_combined() {
        let err = err_of(Script::parse("[[turn]]\nstatus = 500\ntext = \"hi\""));
        assert!(err.contains("cannot be combined"), "got {err}");
    }

    #[test]
    fn a_body_without_a_status_is_rejected_rather_than_ignored() {
        let err = err_of(Script::parse("[[turn]]\ntext = \"hi\"\nbody = \"stray\""));
        assert!(err.contains("only applies alongside"), "got {err}");
    }

    #[test]
    fn a_nonsense_status_fails_at_load() {
        assert!(Script::parse("[[turn]]\nstatus = 42").is_err());
        assert!(Script::parse("[[turn]]\nstatus = 999").is_err());
    }

    /// Only 4xx/5xx fail a request. A 2xx would be an empty *success* that
    /// skips the reply-shape check, and hyper rewrites 1xx to 500 on the wire.
    #[test]
    fn a_status_that_would_not_fail_the_request_is_rejected() {
        for ok in [100, 200, 204, 302, 304, 399] {
            assert!(
                Script::parse(&format!("[[turn]]\nstatus = {ok}")).is_err(),
                "status {ok} must be rejected"
            );
        }
        for fail in [400, 429, 500, 503, 529, 599] {
            assert!(
                Script::parse(&format!("[[turn]]\nstatus = {fail}")).is_ok(),
                "status {fail} must be accepted"
            );
        }
    }

    /// An exhausted script that fails everything is how you drive the
    /// runtime's halt path without scripting each turn.
    #[test]
    fn the_default_can_fail_too() {
        let mut s = Script::parse("[default]\nstatus = 529").unwrap();
        assert!(matches!(
            s.next_outcome("", ""),
            Outcome::Error { status: 529, .. }
        ));
    }

    #[test]
    fn guards_and_repeat_apply_to_error_turns_the_same_way() {
        let mut s = Script::parse(
            r#"
            [[turn]]
            match_user = "flaky"
            status = 429
            repeat = true
            [default]
            text = "fine"
            "#,
        )
        .unwrap();
        for _ in 0..3 {
            assert!(matches!(
                s.next_outcome("", "flaky call"),
                Outcome::Error { status: 429, .. }
            ));
        }
        assert_eq!(s.next_reply("", "anything else").text.unwrap(), "fine");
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

    #[test]
    fn synthetic_turns_expand_to_the_requested_sizes() {
        let mut s = Script::parse("[default]\nreply_tokens = 12\noutput_bytes = 250").unwrap();
        let reply = s.next_reply("", "");
        let text = reply.text.unwrap();
        assert_eq!(text.split(' ').count(), 12);
        assert!(text.ends_with("ten one two"), "got {text}");

        let args: serde_json::Value = serde_json::from_str(&reply.tool_calls[0].arguments).unwrap();
        let printed = args["command"].as_str().unwrap().strip_prefix("echo ");
        assert_eq!(printed.unwrap().len() + 1, 250, "echo adds the newline");
        for bytes in [1, 2, 100, 101, 102] {
            let args = echo_call(bytes).arguments;
            let args: serde_json::Value = serde_json::from_str(&args).unwrap();
            let printed = &args["command"].as_str().unwrap()["echo ".len()..];
            assert_eq!(
                printed.trim_end().len() + 1,
                bytes,
                "echo trims edge spaces"
            );
        }
    }

    #[test]
    fn synthetic_keys_reject_the_same_conflicts_as_spelled_out_replies() {
        for (src, expected) in [
            ("reply_tokens = 3\ntext = \"hi\"", "with `text`"),
            ("reply_tokens = 3\nstatus = 500", "cannot be combined"),
            ("output_bytes = 3\nstatus = 500", "cannot be combined"),
            ("reply_tokens = 0", "non-empty"),
        ] {
            let err = err_of(Script::parse(&format!("[[turn]]\n{src}")));
            assert!(err.contains(expected), "{src}: got {err}");
        }
    }

    #[test]
    fn the_default_takes_no_guards() {
        for guard in [
            "match_user = \"x\"",
            "match_system = \"x\"",
            "repeat = true",
        ] {
            let err = err_of(Script::parse(&format!("[default]\ntext = \"hi\"\n{guard}")));
            assert!(err.contains("no guards"), "{guard}: got {err}");
        }
    }

    fn err_of(r: Result<Script>) -> String {
        match r {
            Err(e) => format!("{e:#}"),
            Ok(_) => panic!("expected an error"),
        }
    }
}

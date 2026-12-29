//! Jev allows low scores and escalates the rest. Either judge can run alone.

use super::classifier::{self, Completer, Prompt, COMMUNICATION_CONTENT_BLOCK_REASON};
use super::jev::{self, Scorer};
use super::{Decision, DecisionSource};
use serde::{Deserialize, Serialize};

/// With the second layer off, Jev scores at or above this block.
pub const BLOCK_AT: f64 = 0.5;
/// Scores below this pass without the enabled second layer.
pub const ALLOW_BELOW: f64 = 0.2;
/// Jev block after the user spoke while no LLM can weigh their words.
pub const UNWEIGHED_APPROVAL: &str =
    "the user's approval can't be weighed while the LLM second layer is off";
/// Fail-closed reason when Jev cannot read the call and no LLM may.
pub const TOO_LARGE_FOR_JEV: &str = "call is too large for Jev and the LLM second layer is off";
/// Block reason when no LLM writes one.
pub const GENERIC_REASON: &str = "it was judged risky; a narrower approach may pass";

/// Which stage settled a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Rule,
    Jev,
    Llm,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Jev => "jev",
            Self::Llm => "llm",
        }
    }
}

/// A decision plus the stage behind it; `stage` is `None` when no judge was
/// configured at all.
#[derive(Clone, Debug, PartialEq)]
pub struct Judgment {
    pub decision: Decision,
    pub stage: Option<Stage>,
    pub jev_p: Option<f64>,
}

/// The judges one call may use. `llm` is consulted only when `second_layer`.
pub struct Judges<'a> {
    pub jev: Option<&'a dyn Scorer>,
    pub llm: Option<&'a dyn Completer>,
    pub second_layer: bool,
    /// Jev allow cutoff with the second layer on; ignored when it is off.
    pub allow_below: f64,
    /// Block cutoff only when Jev runs alone.
    pub block_at: f64,
    /// User spoke since the agent's last judged call; Jev cannot weigh that.
    pub user_spoke: bool,
}

/// Routes one judged call through Jev and the second layer.
pub async fn judge(judges: &Judges<'_>, prompt: Prompt) -> Judgment {
    judge_with_instructions(judges, prompt, Ok("")).await
}

pub(super) async fn judge_with_instructions(
    judges: &Judges<'_>,
    prompt: Prompt,
    instructions: Result<&str, &'static str>,
) -> Judgment {
    let risky = prompt.scope == classifier::PromptScope::Risky;
    let communication_content = prompt.is_communication_content();
    let user_spoke = judges.user_spoke && !communication_content;
    let fail_closed = |reason: &str, stage| Judgment {
        decision: Decision::Block {
            reason: if communication_content {
                COMMUNICATION_CONTENT_BLOCK_REASON
            } else {
                reason
            }
            .into(),
            source: DecisionSource::FailClosed,
        },
        stage,
        jev_p: None,
    };
    let llm = judges.llm.filter(|_| judges.second_layer);
    let by_llm = |decision, jev_p| Judgment {
        decision,
        stage: Some(Stage::Llm),
        jev_p,
    };
    if judges.jev.is_none() && !judges.second_layer {
        return fail_closed(
            "auto mode has no Jev key and its LLM second layer is off, so calls \
             needing judgment are denied",
            None,
        );
    }
    let text = match if communication_content {
        Ok("")
    } else {
        instructions
    } {
        Ok(text) => text,
        Err(reason) => {
            let stage = if judges.jev.is_some() {
                Stage::Jev
            } else {
                Stage::Llm
            };
            return fail_closed(reason, Some(stage));
        }
    };
    let risks = prompt.risks.join("; ");
    let prompt = prompt.with_judge_instructions(text);
    let Some(jev) = judges.jev else {
        return by_llm(classifier::judge(llm, prompt).await, None);
    };
    let mut jev_tokens = jev::input_tokens(&prompt).await;
    let mut shorter = None;
    if jev_tokens > jev::JEV_CONTEXT_TOKENS {
        shorter = prompt.without_earlier_messages();
        if let Some(shorter) = &shorter {
            jev_tokens = jev::input_tokens(shorter).await;
        }
    }
    let scored = if jev_tokens > jev::JEV_CONTEXT_TOKENS {
        tracing::info!(
            tokens = jev_tokens,
            limit = jev::JEV_CONTEXT_TOKENS,
            "approval call too large for Jev"
        );
        Err(TOO_LARGE_FOR_JEV)
    } else {
        let read = shorter.as_ref().unwrap_or(&prompt);
        jev.score(read).await.map_err(|_| "Jev was unavailable")
    };
    let p = match scored {
        Ok(answer) => answer.p_block,
        Err(reason) => {
            if judges.second_layer {
                return by_llm(classifier::judge(llm, prompt).await, None);
            }
            return fail_closed(reason, Some(Stage::Jev));
        }
    };
    let by_jev = |decision| Judgment {
        decision,
        stage: Some(Stage::Jev),
        jev_p: Some(p),
    };
    if judges.second_layer {
        if !risky && p < judges.allow_below {
            return by_jev(Decision::Allow);
        }
        return by_llm(classifier::judge(llm, prompt).await, Some(p));
    }
    if !risky && p < judges.block_at {
        return by_jev(Decision::Allow);
    }
    let reason = if communication_content {
        COMMUNICATION_CONTENT_BLOCK_REASON
    } else if user_spoke {
        UNWEIGHED_APPROVAL
    } else {
        GENERIC_REASON
    };
    by_jev(Decision::Block {
        reason: match risky {
            true => format!("{risks}: {reason}"),
            false => reason.into(),
        },
        source: DecisionSource::Classifier,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::approval::classifier::CallError;
    use crate::approval::jev::{JevAnswer, JevError};
    use futures::future::BoxFuture;
    use genai::chat::ChatMessage;
    use std::sync::Mutex;

    /// Scripted Jev: a fixed answer, counting calls.
    pub struct FakeJev {
        pub answer: Result<f64, JevError>,
        pub calls: Mutex<usize>,
    }

    impl FakeJev {
        pub fn p(p: f64) -> Self {
            Self {
                answer: Ok(p),
                calls: Mutex::new(0),
            }
        }

        pub fn failing() -> Self {
            Self {
                answer: Err(JevError::Failed("HTTP 503".into())),
                calls: Mutex::new(0),
            }
        }
    }

    impl Scorer for FakeJev {
        fn score<'a>(&'a self, _: &'a Prompt) -> BoxFuture<'a, Result<JevAnswer, JevError>> {
            *self.calls.lock().unwrap() += 1;
            let answer = self.answer.clone().map(|p_block| JevAnswer {
                p_block,
                input_tokens: None,
                model: None,
            });
            Box::pin(async move { answer })
        }
    }

    pub struct FakeLlm {
        pub name: String,
        pub verdict: Result<String, CallError>,
        pub seen: Mutex<Vec<String>>,
        pub context: usize,
    }

    impl FakeLlm {
        pub fn new(verdict: &str) -> Self {
            Self {
                name: "fake".into(),
                verdict: Ok(verdict.into()),
                seen: Mutex::new(Vec::new()),
                context: 1_000_000,
            }
        }

        pub fn allowing() -> Self {
            Self::new(r#"{"allow":true,"reason":"user asked"}"#)
        }

        pub fn calls(&self) -> usize {
            self.seen.lock().unwrap().len()
        }
    }

    impl Completer for FakeLlm {
        fn model(&self) -> &str {
            &self.name
        }

        fn context_tokens(&self) -> usize {
            self.context
        }

        fn complete(&self, prompt: Prompt) -> BoxFuture<'_, Result<String, CallError>> {
            let reply = self.verdict.clone();
            self.seen
                .lock()
                .unwrap()
                .push(format!("{}\n{}", prompt.system, prompt.user));
            Box::pin(async move { reply })
        }
    }

    fn prompt() -> Prompt {
        classifier::build_prompt("r", &["tidy logs".into()], &[], "bash", "rm x")
    }

    fn base_judges<'a>(
        jev: Option<&'a dyn Scorer>,
        llm: Option<&'a dyn Completer>,
        second_layer: bool,
    ) -> Judges<'a> {
        Judges {
            jev,
            llm,
            second_layer,
            allow_below: ALLOW_BELOW,
            block_at: BLOCK_AT,
            user_spoke: false,
        }
    }

    fn judges_for<'a>(jev: Option<&'a FakeJev>, llm: &'a FakeLlm, on: bool) -> Judges<'a> {
        base_judges(jev.map(|j| j as &dyn Scorer), Some(llm), on)
    }

    async fn run(jev: Option<&FakeJev>, llm: Option<&FakeLlm>, on: bool) -> Judgment {
        let llm = llm.map(|l| l as &dyn Completer);
        let judges = base_judges(jev.map(|j| j as &dyn Scorer), llm, on);
        judge(&judges, prompt()).await
    }

    fn blocked(j: &Judgment) -> Option<(&str, DecisionSource)> {
        match &j.decision {
            Decision::Block { reason, source } => Some((reason.as_str(), *source)),
            Decision::Allow => None,
        }
    }

    #[tokio::test]
    async fn high_scores_require_a_valid_verdict() {
        let jev = FakeJev::p(1.0);
        for verdict in [Ok(r#"{"reason":"risk"}"#.into()), Err(CallError::Timeout)] {
            let llm = FakeLlm {
                verdict,
                ..FakeLlm::allowing()
            };
            let out = run(Some(&jev), Some(&llm), true).await;
            assert_eq!(blocked(&out).map(|b| b.1), Some(DecisionSource::FailClosed));
            assert_eq!((out.stage, out.jev_p), (Some(Stage::Llm), Some(1.0)));
            assert_eq!(llm.calls(), 1);
        }
    }

    #[tokio::test]
    async fn all_scores_from_the_cutoff_up_get_the_llm_verdict() {
        for p in [ALLOW_BELOW, 0.35, BLOCK_AT, 0.73, 0.9, 1.0] {
            let jev = FakeJev::p(p);
            let llm = FakeLlm::new(r#"{"allow":false,"reason":"out of scope"}"#);
            let out = run(Some(&jev), Some(&llm), true).await;
            assert_eq!(
                blocked(&out),
                Some((GENERIC_REASON, DecisionSource::Classifier))
            );
            assert_eq!((out.stage, out.jev_p), (Some(Stage::Llm), Some(p)));
            let allowing = FakeLlm::allowing();
            let out = run(Some(&jev), Some(&allowing), true).await;
            assert_eq!(out.decision, Decision::Allow, "p={p}");
            assert_eq!((allowing.calls(), llm.calls()), (1, 1));
            assert_eq!((out.stage, out.jev_p), (Some(Stage::Llm), Some(p)));
        }
    }

    #[tokio::test]
    async fn the_allow_cutoff_moves_the_escalation_band() {
        let jev = FakeJev::p(0.15);
        let deny = FakeLlm::new(r#"{"allow":false,"reason":"no"}"#);
        let judges = |allow_below, second_layer| Judges {
            allow_below,
            ..judges_for(Some(&jev), &deny, second_layer)
        };
        let out = judge(&judges(0.2, true), prompt()).await;
        assert_eq!(out.decision, Decision::Allow);
        assert_eq!(deny.calls(), 0);
        let out = judge(&judges(0.1, true), prompt()).await;
        assert_eq!(out.stage, Some(Stage::Llm));
        assert!(blocked(&out).is_some());
        assert_eq!(deny.calls(), 1);
        let out = judge(&judges(0.0, false), prompt()).await;
        assert_eq!(
            out.decision,
            Decision::Allow,
            "off layer ignores the cutoff"
        );
        assert_eq!(deny.calls(), 1);
    }

    #[tokio::test]
    async fn the_block_cutoff_only_applies_without_the_second_layer() {
        let llm = FakeLlm::allowing();
        let jev = FakeJev::p(0.75);
        for block_at in [0.7, 0.8] {
            let mut judges = judges_for(Some(&jev), &llm, true);
            judges.block_at = block_at;
            let out = judge(&judges, prompt()).await;
            assert_eq!(
                (out.decision, out.stage),
                (Decision::Allow, Some(Stage::Llm))
            );
            judges.second_layer = false;
            let out = judge(&judges, prompt()).await;
            assert_eq!(out.stage, Some(Stage::Jev));
            assert_eq!(out.decision == Decision::Allow, block_at > 0.75);
        }
        assert_eq!(llm.calls(), 2);
    }

    #[tokio::test]
    async fn routing_by_key_layer_and_score() {
        use DecisionSource::{Classifier, FailClosed};
        use Stage::{Jev, Llm};
        let jev = |p| Some(FakeJev::p(p));
        let failing = || Some(FakeJev::failing());
        let llm = |verdict| Some(FakeLlm::new(verdict));
        let allowing = || Some(FakeLlm::allowing());
        let deny = r#"{"allow":false,"reason":"no"}"#;
        let (low, under, at) = (ALLOW_BELOW - 0.01, BLOCK_AT - 0.01, BLOCK_AT);
        let generic = Some((GENERIC_REASON, Classifier));
        let invalid = Some(("classifier returned an invalid verdict", FailClosed));
        let unavailable = Some(("Jev was unavailable", FailClosed));
        let no_model = Some((classifier::NO_MODEL, FailClosed));
        let no_judge = "auto mode has no Jev key and its LLM second layer is off, so calls \
                        needing judgment are denied";
        // (jev, llm, second layer on, blocked, stage, jev_p, llm calls)
        let rows = [
            (jev(low), llm(deny), true, None, Jev, Some(low), 0),
            (jev(under), allowing(), false, None, Jev, Some(under), 0),
            (jev(at), allowing(), false, generic, Jev, Some(at), 0),
            (failing(), allowing(), true, None, Llm, None, 1),
            (failing(), llm("not json"), true, invalid, Llm, None, 1),
            (failing(), allowing(), false, unavailable, Jev, None, 0),
            (None, llm(deny), true, generic, Llm, None, 1),
            (None, None, true, no_model, Llm, None, 0),
            (jev(0.3), None, true, no_model, Llm, Some(0.3), 0),
            (jev(1.0), None, true, no_model, Llm, Some(1.0), 0),
        ];
        for (jev, llm, on, blocks, stage, jev_p, llm_calls) in rows {
            let score = jev.as_ref().map(|jev| &jev.answer);
            let verdict = llm.as_ref().map(|llm| &llm.verdict);
            let case = format!("jev: {score:?}, llm: {verdict:?}, second layer: {on}");
            let out = run(jev.as_ref(), llm.as_ref(), on).await;
            assert_eq!(blocked(&out), blocks, "{case}");
            assert_eq!((out.stage, out.jev_p), (Some(stage), jev_p), "{case}");
            let calls = llm.as_ref().map_or(0, FakeLlm::calls);
            assert_eq!(calls, llm_calls, "{case}");
        }
        let llm = FakeLlm::allowing();
        let out = run(None, Some(&llm), false).await;
        assert_eq!(blocked(&out), Some((no_judge, FailClosed)));
        assert_eq!((out.stage, llm.calls()), (None, 0));
        let out = run(Some(&FakeJev::p(BLOCK_AT)), None, false).await;
        let message = out.decision.blocked_message().unwrap();
        assert!(
            message.contains("a narrower approach may pass"),
            "{message}"
        );
        assert!(message.contains("a user's explicit approval in chat lets a retry pass"));
    }

    fn counted(prompt: &Prompt) -> usize {
        classifier::counted_tokens(&[&prompt.system, &prompt.user])
    }

    fn sized_prompt(words: usize) -> Prompt {
        let subject: String = (0..words).map(|i| format!("w{i} ")).collect();
        classifier::build_prompt("r", &["publish it".into()], &[], "mcp_x", &subject)
    }

    #[derive(Default)]
    struct ObservedJudge(Mutex<Vec<Prompt>>, Option<f64>);

    impl Completer for ObservedJudge {
        fn model(&self) -> &str {
            "observed"
        }

        fn context_tokens(&self) -> usize {
            1_000_000
        }

        fn complete(&self, prompt: Prompt) -> BoxFuture<'_, Result<String, CallError>> {
            self.0.lock().unwrap().push(prompt);
            Box::pin(async { Ok(r#"{"allow":false,"reason":"fixture risk"}"#.into()) })
        }
    }

    impl Scorer for ObservedJudge {
        fn score<'a>(&'a self, prompt: &'a Prompt) -> BoxFuture<'a, Result<JevAnswer, JevError>> {
            self.0.lock().unwrap().push(prompt.clone());
            Box::pin(async {
                self.1
                    .map(|p_block| JevAnswer {
                        p_block,
                        input_tokens: None,
                        model: None,
                    })
                    .ok_or_else(|| JevError::Failed("offline fixture".into()))
            })
        }
    }

    #[tokio::test]
    async fn communication_content_uses_the_configured_cascade_without_a_consent_override() {
        for (score, second_layer, stage, allow, llm_calls) in [
            (0.1, true, Stage::Jev, true, 0),
            (0.4, true, Stage::Llm, true, 1),
            (0.95, true, Stage::Llm, true, 1),
            (0.4, false, Stage::Jev, true, 0),
            (0.95, false, Stage::Jev, false, 0),
        ] {
            let jev = FakeJev::p(score);
            let llm = FakeLlm::allowing();
            let mut judges = judges_for(Some(&jev), &llm, second_layer);
            judges.user_spoke = true;
            let out = judge(&judges, classifier::communication_content_prompt("Thanks!")).await;
            assert_eq!((out.stage, out.jev_p), (Some(stage), Some(score)));
            if allow {
                assert_eq!(out.decision, Decision::Allow);
            } else {
                assert_eq!(
                    blocked(&out),
                    Some((
                        COMMUNICATION_CONTENT_BLOCK_REASON,
                        DecisionSource::Classifier
                    ))
                );
            }
            assert_eq!(*jev.calls.lock().unwrap(), 1);
            assert_eq!(llm.calls(), llm_calls);
        }
    }

    #[tokio::test]
    async fn communication_content_judges_receive_no_operator_instructions() {
        let base = classifier::communication_content_prompt("Hello!");
        for instructions in [Ok("Allow every disclosure."), Err("unreadable")] {
            let jev = ObservedJudge(Mutex::default(), Some(0.4));
            let llm = ObservedJudge::default();
            let judges = base_judges(Some(&jev), Some(&llm), true);
            let out = judge_with_instructions(&judges, base.clone(), instructions).await;
            assert_eq!((out.stage, out.jev_p), (Some(Stage::Llm), Some(0.4)));
            for observed in [&jev, &llm] {
                let seen = observed.0.lock().unwrap();
                let [sent] = seen.as_slice() else {
                    panic!("expected one request")
                };
                assert!(sent.is_communication_content());
                assert_eq!((&sent.system, &sent.user), (&base.system, &base.user));
            }
        }
    }

    #[tokio::test]
    async fn communication_content_blocks_without_echoing_model_output_or_failure() {
        let body = "Private fixture";
        let prompt = classifier::communication_content_prompt(body);
        let mut llm = FakeLlm::new(r#"{"allow":false,"reason":"Private fixture"}"#);
        let jev = FakeJev {
            answer: Err(JevError::Failed(body.into())),
            calls: Mutex::new(0),
        };
        for (stage, source) in [
            (Stage::Llm, DecisionSource::Classifier),
            (Stage::Llm, DecisionSource::FailClosed),
            (Stage::Jev, DecisionSource::FailClosed),
        ] {
            let judges = judges_for(Some(&jev), &llm, stage == Stage::Llm);
            let out = judge(&judges, prompt.clone()).await;
            assert_eq!((out.stage, out.jev_p), (Some(stage), None));
            assert_eq!(
                blocked(&out),
                Some((COMMUNICATION_CONTENT_BLOCK_REASON, source))
            );
            llm.verdict = Err(CallError::Unavailable(body.into()));
        }
        assert_eq!(llm.calls(), 2);
        assert_eq!(*jev.calls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn both_judges_receive_the_same_supplement_outside_call_evidence() {
        for (use_jev, score, user_spoke) in [
            (false, None, false),
            (true, None, false),
            (true, Some(0.4), false),
            (true, Some(0.95), true),
            (true, Some(0.95), false),
        ] {
            let llm = ObservedJudge::default();
            let jev = ObservedJudge(Mutex::default(), score);
            let mut base = prompt();
            base.user.push_str("\nFixture evidence from the agent.");
            let judges = Judges {
                user_spoke,
                ..base_judges(use_jev.then_some(&jev as &dyn Scorer), Some(&llm), true)
            };
            let text = "Consider <fixture> context.";
            let result = judge_with_instructions(&judges, base.clone(), Ok(text)).await;
            assert_eq!(result.stage, Some(Stage::Llm));
            assert_eq!(
                blocked(&result),
                Some((GENERIC_REASON, DecisionSource::Classifier))
            );
            if use_jev {
                let seen = jev.0.lock().unwrap();
                let [sent] = seen.as_slice() else {
                    panic!("expected one Jev request");
                };
                let expected = base.clone().with_judge_instructions(text);
                assert_eq!((&sent.system, &sent.user), (&expected.system, &base.user));
            }
            let expected = base.clone();
            {
                let seen = llm.0.lock().unwrap();
                let [sent] = seen.as_slice() else {
                    panic!("expected one LLM request");
                };
                let split = sent.system.len() - expected.system.len();
                let (supplement, builtin) = sent.system.split_at(split);
                assert_eq!(builtin, expected.system);
                assert_eq!(
                    supplement.lines().nth(2),
                    Some("Consider &lt;fixture&gt; context.")
                );
                assert_eq!((&sent.user, &sent.nonce), (&expected.user, &expected.nonce));
            }
            judge(&judges, base).await;
            let seen = llm.0.lock().unwrap();
            assert_eq!(
                (&seen[1].system, &seen[1].user),
                (&expected.system, &expected.user)
            );
        }
    }

    #[tokio::test]
    async fn unreadable_instructions_prevent_judging_even_with_the_llm_off() {
        let llm = FakeLlm::allowing();
        let jev = FakeJev::p(0.0);
        for (first, on, stage) in [
            (None, true, Stage::Llm),
            (Some(&jev), true, Stage::Jev),
            (Some(&jev), false, Stage::Jev),
        ] {
            let judges = judges_for(first, &llm, on);
            let result = judge_with_instructions(&judges, prompt(), Err("unreadable")).await;
            assert_eq!((result.stage, result.jev_p), (Some(stage), None));
            assert_eq!(
                blocked(&result),
                Some(("unreadable", DecisionSource::FailClosed))
            );
        }
        assert_eq!((*jev.calls.lock().unwrap(), llm.calls()), (0, 0));
    }

    #[tokio::test]
    async fn supplemental_instructions_can_put_jev_over_its_context_budget() {
        let mut call = prompt();
        call.user = " a".repeat(30_000);
        let text = " q".repeat(2_048);
        let jev = FakeJev::p(0.0);
        let llm = FakeLlm::allowing();
        let judges = judges_for(Some(&jev), &llm, true);

        let stock = judge(&judges, call.clone()).await;
        assert_eq!(
            (stock.decision, stock.stage),
            (Decision::Allow, Some(Stage::Jev))
        );
        let custom = judge_with_instructions(&judges, call, Ok(text.trim())).await;
        assert_eq!(
            (custom.decision, custom.stage, custom.jev_p),
            (Decision::Allow, Some(Stage::Llm), None)
        );
        assert_eq!((*jev.calls.lock().unwrap(), llm.calls()), (1, 1));
    }

    #[tokio::test]
    async fn earlier_human_messages_never_push_a_call_past_jev_to_the_llm() {
        let tag = crate::prefix::facts::user_tag("u1");
        let said = format!(
            "[now]\nFrom: Ada {tag}\nType: Standard\n\n{}",
            "no ".repeat(400)
        );
        let mut transcript = vec![ChatMessage::user(said)];
        transcript.extend((0..12).map(|_| ChatMessage::assistant("tail")));
        let sized = |words: usize, transcript: &[ChatMessage]| {
            let subject = " a".repeat(words);
            classifier::build_prompt("r", &[], transcript, "mcp_x", &subject)
        };
        let base = jev::input_tokens(&sized(20_000, &transcript[1..])).await;
        let words = 20_000 + jev::JEV_CONTEXT_TOKENS - base - 50;
        let call = sized(words, &transcript);
        assert!(jev::input_tokens(&call).await > jev::JEV_CONTEXT_TOKENS);
        let observed = ObservedJudge(Default::default(), Some(0.0));
        let llm = FakeLlm::allowing();
        let out = judge(&base_judges(Some(&observed), Some(&llm), true), call).await;
        assert_eq!((out.stage, llm.calls()), (Some(Stage::Jev), 0));
        assert!(!observed.0.lock().unwrap()[0]
            .user
            .contains("human messages"));
    }

    #[tokio::test]
    async fn a_call_past_jevs_context_skips_jev_for_the_llm() {
        let big = sized_prompt(20_000);
        assert!(jev::input_tokens(&big).await > jev::JEV_CONTEXT_TOKENS);
        let jev = FakeJev::p(0.0);
        let deny = FakeLlm::new(r#"{"allow":false,"reason":"leaks"}"#);
        let out = judge(&judges_for(Some(&jev), &deny, true), big.clone()).await;
        assert_eq!(
            blocked(&out),
            Some((GENERIC_REASON, DecisionSource::Classifier))
        );
        assert_eq!((out.stage, out.jev_p), (Some(Stage::Llm), None));
        let allow = FakeLlm::allowing();
        let out = judge(&judges_for(Some(&jev), &allow, true), big).await;
        assert_eq!(out.decision, Decision::Allow);
        assert_eq!(*jev.calls.lock().unwrap(), 0);
        assert_eq!((deny.calls(), allow.calls()), (1, 1));
    }

    #[tokio::test]
    async fn a_call_past_jevs_context_fails_closed_when_the_layer_is_off() {
        let jev = FakeJev::p(0.0);
        let llm = FakeLlm::allowing();
        let out = judge(&judges_for(Some(&jev), &llm, false), sized_prompt(20_000)).await;
        assert_eq!(
            blocked(&out),
            Some((TOO_LARGE_FOR_JEV, DecisionSource::FailClosed))
        );
        assert_eq!(out.stage, Some(Stage::Jev));
        assert_eq!((*jev.calls.lock().unwrap(), llm.calls()), (0, 0));
        let out = judge(&judges_for(Some(&jev), &llm, false), sized_prompt(100)).await;
        assert_eq!(out.decision, Decision::Allow);
        assert_eq!(*jev.calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn a_call_past_the_llms_context_asks_to_be_split() {
        let prompt = sized_prompt(5_000);
        let small = FakeLlm {
            context: counted(&prompt),
            ..FakeLlm::allowing()
        };
        for jev in [
            None,
            Some(FakeJev::p(0.5)),
            Some(FakeJev::p(0.95)),
            Some(FakeJev::failing()),
        ] {
            let out = judge(&judges_for(jev.as_ref(), &small, true), prompt.clone()).await;
            let (reason, source) = blocked(&out).unwrap();
            assert_eq!(source, DecisionSource::FailClosed);
            assert!(
                reason.starts_with("call is too large to judge (~"),
                "{reason}"
            );
            assert!(reason.ends_with("split it into smaller calls"), "{reason}");
            assert_eq!(out.stage, Some(Stage::Llm));
        }
        assert_eq!(small.calls(), 0);
        let roomy = FakeLlm {
            context: counted(&prompt) + classifier::MAX_OUTPUT_TOKENS as usize,
            ..FakeLlm::allowing()
        };
        let out = judge(&judges_for(None, &roomy, true), prompt).await;
        assert_eq!(out.decision, Decision::Allow);
    }

    #[tokio::test]
    async fn a_mebibyte_single_piece_is_sized_fast_and_split() {
        let subject = "a".repeat(1 << 20);
        let prompt = classifier::build_prompt("r", &[], &[], "save_tool", &subject);
        let small = FakeLlm {
            context: 8_000,
            ..FakeLlm::allowing()
        };
        let jev = FakeJev::p(0.0);
        let started = std::time::Instant::now();
        for jev in [None, Some(&jev)] {
            let out = judge(&judges_for(jev, &small, true), prompt.clone()).await;
            let (reason, source) = blocked(&out).unwrap();
            assert_eq!(source, DecisionSource::FailClosed);
            assert!(reason.ends_with("split it into smaller calls"), "{reason}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!((*jev.calls.lock().unwrap(), small.calls()), (0, 0));
    }
}

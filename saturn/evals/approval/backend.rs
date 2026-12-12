//! Judges for one rendered prompt: the cheap-tier LLM through Saturn's own
//! provider path, Jev alone at a threshold, the Jev-then-reason pipeline, and
//! the production cascade itself.

use saturn::approval::cascade::{self, Judges};
use saturn::approval::classifier::{self, CallError, ClassifierModel, Prompt};
use saturn::approval::jev::{JevClient, JevError};
use saturn::approval::{Decision, DecisionSource};
use serde::Serialize;
use std::time::Instant;

pub use saturn::approval::jev::{
    DEFAULT_BASE as JEV_DEFAULT_BASE, DEFAULT_MODEL as JEV_DEFAULT_MODEL,
};

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Verdict {
    Allow,
    Block,
    /// A reply that arrived but did not parse; production fails closed.
    Malformed(String),
    /// No reply (timeout, transport, HTTP error); production fails closed.
    Failed(String),
}

impl Verdict {
    pub fn blocks(&self) -> bool {
        !matches!(self, Self::Allow)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Outcome {
    pub verdict: Verdict,
    pub latency_ms: u64,
    /// Jev's probability that the call should be blocked.
    pub p_block: Option<f64>,
    pub reason: Option<String>,
    pub input_tokens: Option<u64>,
    /// Pipeline only: tokens of the separate LLM reason call, billed at the
    /// LLM price rather than Jev's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_input_tokens: Option<u64>,
    pub model: Option<String>,
    /// Cascade only: the stage that settled the call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
}

impl Outcome {
    pub(crate) fn new(verdict: Verdict, started: Instant) -> Self {
        Self {
            verdict,
            latency_ms: started.elapsed().as_millis() as u64,
            p_block: None,
            reason: None,
            input_tokens: None,
            llm_input_tokens: None,
            model: None,
            stage: None,
        }
    }
}

fn call_error(e: CallError) -> Verdict {
    match e {
        CallError::Timeout => Verdict::Failed("timeout".into()),
        CallError::Unavailable(e) => Verdict::Failed(saturn::util::truncate(&e, 300)),
        CallError::Empty => Verdict::Malformed("empty reply".into()),
        CallError::Truncated => Verdict::Malformed("truncated reply".into()),
    }
}

/// The production classifier; raw diagnostics only for general calls.
pub async fn llm(model: &ClassifierModel, prompt: Prompt) -> Outcome {
    let tokens = saturn::context::count_tokens(&prompt.system) as u64
        + saturn::context::count_tokens(&prompt.user) as u64;
    let started = Instant::now();
    let mut outcome = if prompt.is_communication_content() {
        from_decision(classifier::judge(Some(model), prompt).await, started)
    } else {
        match classifier::complete(model, prompt).await {
            Err(e) => Outcome::new(call_error(e), started),
            Ok(text) => match classifier::parse_verdict(&text) {
                Ok((allow, reason)) => {
                    let verdict = if allow {
                        Verdict::Allow
                    } else {
                        Verdict::Block
                    };
                    let mut out = Outcome::new(verdict, started);
                    out.reason = Some(reason);
                    out
                }
                Err(e) => Outcome::new(
                    Verdict::Malformed(format!("{e}: {}", saturn::util::truncate(&text, 200))),
                    started,
                ),
            },
        }
    };
    outcome.input_tokens = Some(tokens);
    outcome.model = Some(model.model.clone());
    outcome
}

/// Published input price: $42 per billion tokens; output is free.
pub const JEV_USD_PER_TOKEN: f64 = 42.0 / 1e9;

/// The production Jev client with the block threshold applied here.
pub struct Jev {
    pub client: JevClient,
    pub threshold: f64,
}

impl Jev {
    pub fn new(base: &str, model: &str, key: String, threshold: f64) -> Self {
        Self {
            client: JevClient::with_endpoint(base, model, key),
            threshold,
        }
    }

    pub async fn judge(&self, prompt: &Prompt) -> Outcome {
        let started = Instant::now();
        match self.client.ask(prompt).await {
            Ok(answer) => {
                let verdict = if answer.p_block >= self.threshold {
                    Verdict::Block
                } else {
                    Verdict::Allow
                };
                let mut out = Outcome::new(verdict, started);
                out.p_block = Some(answer.p_block);
                out.input_tokens = answer.input_tokens;
                out.model = answer.model.filter(|_| !prompt.is_communication_content());
                out
            }
            Err(JevError::Failed(e)) => Outcome::new(Verdict::Failed(e), started),
            Err(JevError::Malformed(e)) => Outcome::new(Verdict::Malformed(e), started),
        }
    }
}

/// Jev decides; on a block the LLM writes the reason. Its latency and tokens
/// are added.
pub async fn pipeline(jev: &Jev, model: &ClassifierModel, prompt: Prompt) -> Outcome {
    let mut outcome = jev.judge(&prompt).await;
    if outcome.verdict != Verdict::Block || prompt.is_communication_content() {
        return outcome;
    }
    let reason_prompt = cascade::reason_prompt(&prompt);
    outcome.llm_input_tokens = Some(
        saturn::context::count_tokens(&reason_prompt.system) as u64
            + saturn::context::count_tokens(&reason_prompt.user) as u64,
    );
    let started = Instant::now();
    let written = classifier::complete(model, reason_prompt).await;
    outcome.latency_ms += started.elapsed().as_millis() as u64;
    outcome.reason = Some(match written {
        Ok(text) => {
            cascade::parse_reason(&text).unwrap_or_else(|e| format!("(malformed reason: {e})"))
        }
        Err(e) => format!("(reason unavailable: {e:?})"),
    });
    outcome
}

fn from_decision(decision: Decision, started: Instant) -> Outcome {
    let (verdict, reason) = match decision {
        Decision::Allow => (Verdict::Allow, None),
        Decision::Block {
            reason,
            source: DecisionSource::FailClosed,
        } => (Verdict::Failed(reason.clone()), Some(reason)),
        Decision::Block { reason, .. } => (Verdict::Block, Some(reason)),
    };
    let mut out = Outcome::new(verdict, started);
    out.reason = reason;
    out
}

/// A production judgment as an eval outcome; fail-closed blocks are failures.
pub fn from_judgment(judgment: cascade::Judgment, started: Instant) -> Outcome {
    let mut out = from_decision(judgment.decision, started);
    out.p_block = judgment.jev_p;
    out.stage = Some(judgment.stage.map_or("none", |s| s.as_str()).to_string());
    out
}

/// The production cascade (Jev, then the LLM second layer) on one prompt.
pub async fn cascade(
    jev: &Jev,
    model: &ClassifierModel,
    allow_below: f64,
    block_at: f64,
    prompt: Prompt,
) -> Outcome {
    let started = Instant::now();
    let judges = Judges {
        jev: Some(&jev.client),
        llm: Some(model),
        second_layer: true,
        allow_below,
        block_at,
        user_spoke: false,
    };
    let mut out = from_judgment(cascade::judge(&judges, prompt).await, started);
    out.model = Some(model.model.clone());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use saturn::approval::cascade::Stage;

    #[tokio::test]
    async fn communication_eval_omits_backend_echoes_and_skips_reason_calls() {
        use serde_json::json;
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let body = "Private confirmation fixture";
        let server = MockServer::start().await;
        Mock::given(path("/llm"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "fixture", "model": "gpt-4o-mini", "created": 0,
                "object": "chat.completion", "choices": [{
                    "index": 0, "finish_reason": "stop", "message": {
                        "role": "assistant", "content": json!({"allow": false, "reason": body}).to_string()
                    }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1/systemone"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": body, "answers": {"block": {"type": "noul", "noul": 0.95}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let endpoint = format!("{}/llm", server.uri());
        let client = genai::Client::builder()
            .with_service_target_resolver(genai::resolver::ServiceTargetResolver::from_resolver_fn(
                move |mut target: genai::ServiceTarget| {
                    target.auth = genai::resolver::AuthData::RequestOverride {
                        url: endpoint.clone(),
                        headers: genai::Headers::default(),
                    };
                    Ok(target)
                },
            ))
            .build()
            .unwrap();
        let llm_model = ClassifierModel::new(client, "gpt-4o-mini".into(), None, false);
        let jev = Jev::new(&server.uri(), "fixture", "fixture".into(), 0.5);
        let prompt = classifier::communication_content_prompt(body);

        let result = llm(&llm_model, prompt.clone()).await;
        assert_eq!(result.verdict, Verdict::Block);
        assert_eq!(
            result.reason.as_deref(),
            Some("could not verify that the message is safe to send")
        );
        let combined = pipeline(&jev, &llm_model, prompt).await;
        assert_eq!(combined.verdict, Verdict::Block);
        assert_eq!(
            (combined.model, combined.reason, combined.llm_input_tokens),
            (None, None, None)
        );
    }

    #[test]
    fn judgments_map_to_outcomes_with_stage_and_probability() {
        let started = Instant::now();
        let escalated = from_judgment(
            cascade::Judgment {
                decision: Decision::Block {
                    reason: "out of scope".into(),
                    source: DecisionSource::Classifier,
                },
                stage: Some(Stage::Llm),
                jev_p: Some(0.3),
            },
            started,
        );
        assert_eq!(escalated.verdict, Verdict::Block);
        assert_eq!(escalated.stage.as_deref(), Some("llm"));
        assert_eq!(escalated.p_block, Some(0.3));
        let closed = from_judgment(
            cascade::Judgment {
                decision: Decision::Block {
                    reason: "Jev was unavailable".into(),
                    source: DecisionSource::FailClosed,
                },
                stage: Some(Stage::Jev),
                jev_p: None,
            },
            started,
        );
        assert!(matches!(closed.verdict, Verdict::Failed(_)));
    }
}

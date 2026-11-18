//! Real provider prompt tokens per token Saturn counts (cl100k).
//!
//! Windows, thresholds and tails are provider tokens, but no Claude tokenizer
//! is available, so Saturn counts cl100k and scales by the ratio the provider
//! reported for the last request it sent for the same agent and model
//! (`usage.prompt_tokens` ÷ Saturn's count of that request). Before any
//! reading, Anthropic models assume a conservative ratio; every other provider
//! keeps the plain cl100k count. Readings persist per agent in `settings`
//! (`token_ratio:<agent id>`), so a restart doesn't fall back to the default.
//! Ephemeral forks share their parent's history, so they start from the
//! parent's reading and never store their own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// Ratio assumed for Anthropic models before the provider reports usage.
pub const ANTHROPIC_DEFAULT_RATIO: f64 = 2.0;

/// Readings below this are treated as misreported (e.g. a gateway omitting
/// cached tokens) and ignored rather than shrinking the counted budget.
const MIN_PLAUSIBLE_RATIO: f64 = 0.5;

/// Upper bound for a reading.
const MAX_RATIO: f64 = 3.0;

/// Readings that move less than this aren't rewritten to the database.
const PERSIST_DELTA: f64 = 0.01;

/// Last reading per agent: (model, ratio). Outlives the per-turn context.
static READINGS: LazyLock<Mutex<HashMap<String, (String, f64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The agent whose reading `agent` uses: a fork's parent, else itself.
pub fn reading_agent(agent: &crate::db::Agent) -> &str {
    agent.ephemeral_parent_id.as_deref().unwrap_or(&agent.id)
}

/// Whether genai routes `model` to the Anthropic adapter.
pub fn is_anthropic_model(model: &str) -> bool {
    genai::adapter::AdapterKind::from_model(model)
        .is_ok_and(|kind| kind == genai::adapter::AdapterKind::Anthropic)
}

/// A turn's ratio, shared by its budget checks and updated after every
/// response that reports usage.
#[derive(Clone, Debug)]
pub struct TokenRatio(Arc<AtomicU64>);

impl Default for TokenRatio {
    /// Plain cl100k counting.
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl TokenRatio {
    pub fn new(ratio: f64) -> Self {
        Self(Arc::new(AtomicU64::new(ratio.to_bits())))
    }

    /// The agent's last reading for `model`, else the model's default.
    pub fn for_agent(agent_id: &str, model: &str) -> Self {
        Self::new(
            reading(agent_id, model).unwrap_or(if is_anthropic_model(model) {
                ANTHROPIC_DEFAULT_RATIO
            } else {
                1.0
            }),
        )
    }

    /// Adopt the agent's persisted reading for `model` when this process has
    /// none yet (first turn after a restart).
    pub async fn restore(&self, pool: &sqlx::SqlitePool, agent_id: &str, model: &str) {
        if reading(agent_id, model).is_some() {
            return;
        }
        let Ok(Some(json)) = crate::db::get_setting(pool, &setting_key(agent_id)).await else {
            return;
        };
        let Ok((read_model, ratio)) = serde_json::from_str::<(String, f64)>(&json) else {
            return;
        };
        if read_model != model || !plausible(ratio) {
            return;
        }
        let ratio = ratio.min(MAX_RATIO);
        self.0.store(ratio.to_bits(), Ordering::Relaxed);
        READINGS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(agent_id.to_string())
            .or_insert((read_model, ratio));
    }

    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Relaxed))
    }

    /// Counted tokens that fit in `real` provider tokens.
    pub fn counted(&self, real: usize) -> usize {
        (real as f64 / self.get()) as usize
    }

    /// Provider tokens estimated for `counted` tokens.
    pub fn real(&self, counted: usize) -> usize {
        (counted as f64 * self.get()).ceil() as usize
    }

    /// Record the provider's prompt size for a request Saturn counted at
    /// `counted`. Stored and persisted under `agent_id` when it moved; `None`
    /// (an ephemeral fork) only updates this turn. Returns the ratio now in
    /// effect, or `None` when the reading was ignored as implausible.
    pub async fn record(
        &self,
        pool: &sqlx::SqlitePool,
        agent_id: Option<&str>,
        model: &str,
        real: usize,
        counted: usize,
    ) -> Option<f64> {
        if counted == 0 {
            return None;
        }
        let ratio = real as f64 / counted as f64;
        if !plausible(ratio) {
            return None;
        }
        let ratio = ratio.min(MAX_RATIO);
        self.0.store(ratio.to_bits(), Ordering::Relaxed);
        let Some(agent_id) = agent_id else {
            return Some(ratio);
        };
        let previous = READINGS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(agent_id.to_string(), (model.to_string(), ratio));
        let moved = previous.is_none_or(|(read_model, read_ratio)| {
            read_model != model || (read_ratio - ratio).abs() >= PERSIST_DELTA
        });
        if moved {
            let json = serde_json::json!([model, ratio]).to_string();
            if let Err(error) = crate::db::set_setting(pool, &setting_key(agent_id), &json).await {
                tracing::warn!(%agent_id, %error, "Failed to persist the token ratio");
            }
        }
        Some(ratio)
    }
}

fn setting_key(agent_id: &str) -> String {
    format!("token_ratio:{agent_id}")
}

fn plausible(ratio: f64) -> bool {
    ratio.is_finite() && ratio >= MIN_PLAUSIBLE_RATIO
}

fn reading(agent_id: &str, model: &str) -> Option<f64> {
    READINGS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(agent_id)
        .filter(|(read_model, _)| read_model == model)
        .map(|&(_, ratio)| ratio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readings_scale_budgets_and_persist_per_agent_and_model() {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .create_if_missing(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        crate::db::run_migrations(&pool).await.unwrap();
        let agent = "calibration-unit-agent";
        let opus = "anthropic::claude-opus-5-5";
        let ratio = TokenRatio::for_agent(agent, opus);
        assert_eq!(ratio.get(), ANTHROPIC_DEFAULT_RATIO);
        assert_eq!(TokenRatio::for_agent(agent, "gpt-5.5").get(), 1.0);

        assert_eq!(
            ratio.record(&pool, Some(agent), opus, 13_000, 10_000).await,
            Some(1.3)
        );
        assert_eq!(ratio.counted(800_000), 615_384);
        assert_eq!(ratio.real(10_000), 13_000);
        // The next turn starts from the reading; another model doesn't.
        assert_eq!(TokenRatio::for_agent(agent, opus).get(), 1.3);
        assert_eq!(
            TokenRatio::for_agent(agent, "claude-sonnet-4-6").get(),
            ANTHROPIC_DEFAULT_RATIO
        );

        // A restart (empty process cache) restores the persisted reading.
        READINGS.lock().unwrap().remove(agent);
        let restarted = TokenRatio::for_agent(agent, opus);
        assert_eq!(restarted.get(), ANTHROPIC_DEFAULT_RATIO);
        restarted.restore(&pool, agent, opus).await;
        assert_eq!(restarted.get(), 1.3);
        let other = TokenRatio::for_agent(agent, "claude-sonnet-4-6");
        other.restore(&pool, agent, "claude-sonnet-4-6").await;
        assert_eq!(other.get(), ANTHROPIC_DEFAULT_RATIO);

        // A fork's reading only lasts its turn.
        let fork = TokenRatio::for_agent(agent, opus);
        assert_eq!(
            fork.record(&pool, None, opus, 15_000, 10_000).await,
            Some(1.5)
        );
        assert_eq!(TokenRatio::for_agent(agent, opus).get(), 1.3);

        // Implausible readings are ignored; high ones are capped.
        assert_eq!(
            ratio.record(&pool, Some(agent), opus, 3, 10_000).await,
            None
        );
        assert_eq!(ratio.get(), 1.3);
        assert_eq!(
            ratio.record(&pool, Some(agent), opus, 90_000, 10_000).await,
            Some(MAX_RATIO)
        );
        assert_eq!(ratio.record(&pool, Some(agent), opus, 9_000, 0).await, None);
    }
}

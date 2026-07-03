//! Render a schedule integration as a single human-readable line for the
//! Integrations row + detail modal. Recurring → cron→English + countdown;
//! one-shot → "Once, in 2h 14m". Falls back to raw cron when the parser
//! doesn't recognize the pattern.

use crate::helpers::cron::human_readable_cron;
use crate::helpers::format::relative_future;
use crate::models::{Integration, IntegrationConfig};

/// Single-sentence summary suitable for a row body or modal headline.
pub fn human_readable_schedule(integration: &Integration) -> String {
    let IntegrationConfig::Schedule(cfg) = &integration.config else {
        return String::new();
    };

    // next_fire_at is on both envelope (contract) and config; prefer envelope.
    let next_fire_at = integration.next_fire_at.or(cfg.next_fire_at);

    if cfg.oneshot {
        let fa = cfg.fire_at.or(next_fire_at);
        return match fa {
            Some(fa) => format!("Once, {}", relative_future(fa as f64)),
            None => "One-shot".to_string(),
        };
    }

    let cron_str = cfg.cron.as_deref().unwrap_or("");
    // next_fire_at makes the cron render in local tz (Saturn evaluates in UTC).
    let when =
        human_readable_cron(cron_str, next_fire_at).unwrap_or_else(|| format!("Cron: {cron_str}"));

    if cfg.enabled == Some(false) {
        return format!("{when} (paused)");
    }

    match next_fire_at {
        Some(fa) => format!("{when}, {}", relative_future(fa as f64)),
        None => when,
    }
}

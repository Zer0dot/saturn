//! One-line watcher summary: cadence plus the most relevant status.

use crate::helpers::format::relative_time;
use crate::models::{Integration, IntegrationConfig};

/// Human cadence for `interval_seconds`; `0` is continuous (long-poll) mode.
pub fn humanize_interval(seconds: u32) -> String {
    match (seconds / 3600, seconds % 3600 / 60, seconds % 60) {
        (0, 0, 0) => "Continuous".to_string(),
        (0, 0, s) => format!("Every {s}s"),
        (0, m, 0) => format!("Every {m}m"),
        (0, m, s) => format!("Every {m}m {s}s"),
        (h, 0, _) => format!("Every {h}h"),
        (h, m, _) => format!("Every {h}h {m}m"),
    }
}

/// Single-sentence summary for the row body.
pub fn human_readable_watcher(integration: &Integration) -> String {
    let IntegrationConfig::Watcher(cfg) = &integration.config else {
        return String::new();
    };

    let cadence = humanize_interval(cfg.interval_seconds);

    if !cfg.enabled {
        return format!("{cadence} (paused)");
    }
    if cfg.consecutive_errors > 0 {
        return format!("{cadence} (errors: {})", cfg.consecutive_errors);
    }

    if let Some(last_fire) = integration.last_fire_at {
        return format!("{cadence}, last fired {}", relative_time(last_fire as f64));
    }
    if let Some(last_poll) = cfg.last_polled_at {
        return format!(
            "{cadence}, polling (last {})",
            relative_time(last_poll as f64)
        );
    }
    format!("{cadence}, never fired")
}

#[cfg(test)]
mod tests {
    #[test]
    fn intervals_render_as_the_largest_two_units() {
        for (seconds, cadence) in [
            (0, "Continuous"),
            (45, "Every 45s"),
            (60, "Every 1m"),
            (90, "Every 1m 30s"),
            (3600, "Every 1h"),
            (3659, "Every 1h"),
            (3725, "Every 1h 2m"),
        ] {
            assert_eq!(super::humanize_interval(seconds), cadence);
        }
    }
}

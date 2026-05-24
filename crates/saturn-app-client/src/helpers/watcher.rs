//! Render a watcher integration as a single human-readable line for the
//! Integrations row + detail modal. Cadence + most-relevant-status mix:
//! "Continuous, last fired 2m ago" / "Every 30s, never fired" /
//! "Every 30s (paused)" / "Every 30s (errors: 3)".

use crate::helpers::format::relative_time;
use crate::models::{Integration, IntegrationConfig};

/// Convert `interval_seconds` to a human cadence. `0` is the headline
/// "continuous mode" (re-issue immediately on exit) used by long-poll
/// APIs to land sub-3s alerts.
pub fn humanize_interval(seconds: u32) -> String {
    if seconds == 0 {
        return "Continuous".to_string();
    }
    if seconds < 60 {
        return format!("Every {seconds}s");
    }
    if seconds < 3600 {
        let m = seconds / 60;
        let s = seconds % 60;
        if s == 0 {
            return format!("Every {m}m");
        }
        return format!("Every {m}m {s}s");
    }
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    if m == 0 {
        format!("Every {h}h")
    } else {
        format!("Every {h}h {m}m")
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

    // Prefer envelope-side last_fire_at; fall back to nothing if absent.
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

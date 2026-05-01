//! Render 6-field cron expressions (sec min hour dom month dow) as English
//! for the schedule UI. AMS uses the `cron` 0.12 flavor — 6 or 7 fields,
//! NOT 5-field POSIX. We match a small set of common shapes; anything
//! unrecognized falls back to the raw expression.

/// Convert a cron expression to a human-readable description.
/// Returns `None` if we can't recognize the pattern — caller should fall
/// back to displaying the raw cron string.
pub fn human_readable_cron(cron: &str) -> Option<String> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() < 6 || parts.len() > 7 {
        return None;
    }
    let (sec, min, hour, dom, _mon, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
    if sec != "0" {
        return None;
    }

    let dom_any = matches!(dom, "*" | "?");
    let dow_any = matches!(dow, "*" | "?");

    // Every N minutes: 0 */N * ? * * (or * for ?/dom/dow)
    if let Some(n) = step_after_star(min) {
        if hour == "*" && dom_any && dow_any {
            return Some(if n == 1 { "Every minute".into() } else { format!("Every {n} minutes") });
        }
    }

    // Hourly on the dot: 0 0 * * * *
    if min == "0" && hour == "*" && dom_any && dow_any {
        return Some("Every hour".into());
    }

    // Every N hours: 0 0 */N ? * *
    if min == "0" {
        if let Some(n) = step_after_star(hour) {
            if dom_any && dow_any {
                return Some(if n == 1 { "Every hour".into() } else { format!("Every {n} hours") });
            }
        }
    }

    // Daily at H:M
    if let (Some(m), Some(h)) = (parse_int(min), parse_int(hour)) {
        if dom_any && dow_any {
            return Some(format!("Every day at {}", fmt_time(h, m)));
        }
        // Weekdays / specific days at H:M
        if dom_any {
            if let Some(label) = day_of_week_label(dow) {
                return Some(format!("{label} at {}", fmt_time(h, m)));
            }
        }
        // First of the month at H:M
        if dow_any && dom == "1" {
            return Some(format!("First of every month at {}", fmt_time(h, m)));
        }
    }

    None
}

fn parse_int(s: &str) -> Option<u32> {
    s.parse().ok()
}

/// Parse the `N` from a `*/N` step expression. Returns `None` if not in that form.
fn step_after_star(s: &str) -> Option<u32> {
    s.strip_prefix("*/").and_then(|n| n.parse().ok())
}

/// Format an hour/minute pair as 12-hour-clock English (e.g. "9:00 AM", "1:30 PM").
fn fmt_time(hour: u32, min: u32) -> String {
    let (h12, suffix) = match hour {
        0 => (12, "AM"),
        1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        _ => (hour - 12, "PM"),
    };
    if min == 0 {
        format!("{h12}:00 {suffix}")
    } else {
        format!("{h12}:{min:02} {suffix}")
    }
}

/// Render a day-of-week field as English. Recognizes single days
/// (numeric or named) and the MON-FRI weekday range.
fn day_of_week_label(dow: &str) -> Option<String> {
    let upper = dow.to_uppercase();
    if upper == "MON-FRI" || upper == "1-5" {
        return Some("Weekdays".into());
    }
    if upper == "SAT,SUN" || upper == "SUN,SAT" || upper == "0,6" || upper == "6,0" {
        return Some("Weekends".into());
    }
    let day = match upper.as_str() {
        "0" | "SUN" => "Sunday",
        "1" | "MON" => "Monday",
        "2" | "TUE" => "Tuesday",
        "3" | "WED" => "Wednesday",
        "4" | "THU" => "Thursday",
        "5" | "FRI" => "Friday",
        "6" | "SAT" => "Saturday",
        _ => return None,
    };
    Some(format!("Every {day}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_patterns() {
        assert_eq!(human_readable_cron("0 0 9 * * *").as_deref(), Some("Every day at 9:00 AM"));
        assert_eq!(human_readable_cron("0 30 14 * * *").as_deref(), Some("Every day at 2:30 PM"));
        assert_eq!(human_readable_cron("0 0 9 ? * MON").as_deref(), Some("Every Monday at 9:00 AM"));
        assert_eq!(human_readable_cron("0 0 9 ? * MON-FRI").as_deref(), Some("Weekdays at 9:00 AM"));
        assert_eq!(human_readable_cron("0 */15 * ? * *").as_deref(), Some("Every 15 minutes"));
        assert_eq!(human_readable_cron("0 0 * ? * *").as_deref(), Some("Every hour"));
        assert_eq!(human_readable_cron("0 0 0 1 * ?").as_deref(), Some("First of every month at 12:00 AM"));
    }

    #[test]
    fn fallthroughs() {
        assert!(human_readable_cron("not a cron").is_none());
        assert!(human_readable_cron("0 0 0 0 0").is_none()); // 5-field POSIX
        assert!(human_readable_cron("30 0 9 * * *").is_none()); // sec != 0
    }
}

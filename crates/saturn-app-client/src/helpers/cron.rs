//! Render 6-field cron expressions (sec min hour dom month dow, NOT 5-field
//! POSIX) as English for the schedule UI; unrecognized shapes fall back to
//! the raw expression. Saturn evaluates cron in UTC; passing `next_fire_at`
//! (epoch secs) renders local time via the browser's Date, else falls back
//! to the cron's literal UTC fields.

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsValue;

/// Convert a cron expression to a human-readable description; `None` if
/// unrecognized, so the caller can fall back to the raw cron string.
pub fn human_readable_cron(cron: &str, next_fire_at: Option<i64>) -> Option<String> {
    let parts: Vec<&str> = cron.split_whitespace().collect();
    if parts.len() < 6 || parts.len() > 7 {
        return None;
    }
    let (sec, min, hour, dom, _mon, dow) =
        (parts[0], parts[1], parts[2], parts[3], parts[4], parts[5]);
    if sec != "0" {
        return None;
    }

    let dom_any = matches!(dom, "*" | "?");
    let dow_any = matches!(dow, "*" | "?");

    // Every N minutes: 0 */N * ? * * — no time-of-day, no tz issue.
    if let Some(n) = step_after_star(min) {
        if hour == "*" && dom_any && dow_any {
            return Some(if n == 1 {
                "Every minute".into()
            } else {
                format!("Every {n} minutes")
            });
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
                return Some(if n == 1 {
                    "Every hour".into()
                } else {
                    format!("Every {n} hours")
                });
            }
        }
    }

    // Time-of-day fields (UTC): prefer next_fire_at (DST-correct) over tz-shift
    // — tz-shift can land weekly DOW on the wrong day across midnight wraps.
    let local = next_fire_at.and_then(local_components);
    let (h, m) = match (local, parse_int(min), parse_int(hour)) {
        (Some(c), _, _) => (c.hour, c.minute),
        (None, Some(m), Some(h)) => utc_to_local_hm(h, m),
        _ => return None,
    };

    if dom_any && dow_any {
        return Some(format!("Every day at {}", fmt_time(h, m)));
    }
    if dom_any {
        // Weekly: prefer local DOW — cron's UTC day can shift to a different weekday.
        if let Some(c) = local {
            if let Some(name) = local_dow_name(c.day_of_week) {
                return Some(format!("Every {name} at {}", fmt_time(h, m)));
            }
        }
        if let Some(label) = day_of_week_label(dow) {
            return Some(format!("{label} at {}", fmt_time(h, m)));
        }
    }
    if dow_any && dom == "1" {
        return Some(format!("First of every month at {}", fmt_time(h, m)));
    }

    None
}

/// Convert UTC (hour, minute) to local via the browser's tz offset (wraps
/// across midnight); no-op on the native target.
#[cfg(target_arch = "wasm32")]
fn utc_to_local_hm(hour: u32, minute: u32) -> (u32, u32) {
    let offset_min = js_sys::Date::new_0().get_timezone_offset() as i32;
    let total_utc = hour as i32 * 60 + minute as i32;
    let total_local = total_utc - offset_min;
    let wrapped = total_local.rem_euclid(1440);
    ((wrapped / 60) as u32, (wrapped % 60) as u32)
}

#[cfg(not(target_arch = "wasm32"))]
fn utc_to_local_hm(hour: u32, minute: u32) -> (u32, u32) {
    (hour, minute)
}

#[derive(Debug, Clone, Copy)]
struct LocalTime {
    hour: u32,
    minute: u32,
    day_of_week: u32, // 0=Sun..6=Sat (matches js_sys::Date::get_day)
}

#[cfg(target_arch = "wasm32")]
fn local_components(epoch_secs: i64) -> Option<LocalTime> {
    let date = js_sys::Date::new(&JsValue::from_f64((epoch_secs as f64) * 1000.0));
    Some(LocalTime {
        hour: date.get_hours(),
        minute: date.get_minutes(),
        day_of_week: date.get_day(),
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn local_components(_epoch_secs: i64) -> Option<LocalTime> {
    // Native tests fall back to cron's literal fields; wasm uses js_sys::Date.
    None
}

fn local_dow_name(day_of_week: u32) -> Option<&'static str> {
    match day_of_week {
        0 => Some("Sunday"),
        1 => Some("Monday"),
        2 => Some("Tuesday"),
        3 => Some("Wednesday"),
        4 => Some("Thursday"),
        5 => Some("Friday"),
        6 => Some("Saturday"),
        _ => None,
    }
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

/// Render a day-of-week field as English (single days, numeric/named, or MON-FRI).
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

    // Tests pass None for next_fire_at; cron's literal fields drive the output.

    #[test]
    fn common_patterns() {
        assert_eq!(
            human_readable_cron("0 0 9 * * *", None).as_deref(),
            Some("Every day at 9:00 AM")
        );
        assert_eq!(
            human_readable_cron("0 30 14 * * *", None).as_deref(),
            Some("Every day at 2:30 PM")
        );
        assert_eq!(
            human_readable_cron("0 0 9 ? * MON", None).as_deref(),
            Some("Every Monday at 9:00 AM")
        );
        assert_eq!(
            human_readable_cron("0 0 9 ? * MON-FRI", None).as_deref(),
            Some("Weekdays at 9:00 AM")
        );
        assert_eq!(
            human_readable_cron("0 */15 * ? * *", None).as_deref(),
            Some("Every 15 minutes")
        );
        assert_eq!(
            human_readable_cron("0 0 * ? * *", None).as_deref(),
            Some("Every hour")
        );
        assert_eq!(
            human_readable_cron("0 0 0 1 * ?", None).as_deref(),
            Some("First of every month at 12:00 AM")
        );
    }

    #[test]
    fn fallthroughs() {
        assert!(human_readable_cron("not a cron", None).is_none());
        assert!(human_readable_cron("0 0 0 0 0", None).is_none()); // 5-field POSIX
        assert!(human_readable_cron("30 0 9 * * *", None).is_none()); // sec != 0
    }
}

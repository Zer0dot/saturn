//! Typewriter rAF loop for the streaming preview, at `typewriter_rate_cps`
//! (× `typewriter_drain_multiplier` after the stream ends). Cancelled by
//! generation: the loop stops once `anim_id` no longer matches, so callers
//! cancel by writing `None`. `visible_len` is a char count, not a byte
//! index: the render site slices via `char_indices`.

use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::prelude::*;

use super::hooks::set_if_mounted;
use crate::models::{StreamingState, UiState};
use saturn_app_client::dom::run_frames;

static NEXT_ANIM_ID: AtomicU64 = AtomicU64::new(1);

/// Signals the typewriter rAF loop reads/writes.
pub struct TypewriterSignals {
    pub streaming: Signal<StreamingState>,
    pub ui: Signal<UiState>,
    pub stream_target: Signal<Option<String>>,
    pub visible_len: Signal<usize>,
    pub anim_id: Signal<Option<u64>>,
    pub needs_scroll: Signal<bool>,
    pub is_at_bottom: Signal<bool>,
}

/// Spawn the typewriter rAF loop for `agent_id`; call only when `anim_id`
/// is `None`. Stopping leaves the text for HistoryView's drain branch to
/// clear atomically (no flash).
pub fn start_typewriter(mut signals: TypewriterSignals, agent_id: String) {
    let anim_id = NEXT_ANIM_ID.fetch_add(1, Ordering::Relaxed);
    signals.anim_id.set(Some(anim_id));
    let mut last = js_sys::Date::now();
    let mut carry = 0.0;
    run_frames(move || step(&mut signals, &agent_id, anim_id, &mut last, &mut carry).is_some());
}

/// One frame's effect on the visible prefix.
#[derive(Debug, PartialEq)]
enum Tick {
    /// Caught up after the stream ended.
    Stop,
    /// Typewriter disabled: show all of the target.
    Snap,
    /// Show this many chars and keep running.
    Show(usize),
}

fn advance(
    ui: &UiState,
    visible: usize,
    total: usize,
    live: bool,
    dt_secs: f64,
    carry: &mut f64,
) -> Tick {
    if visible >= total && !live {
        return Tick::Stop;
    }
    if !ui.typewriter_enabled {
        return Tick::Snap;
    }
    let mut rate = ui.typewriter_rate_cps.max(1.0);
    if !live {
        rate *= ui.typewriter_drain_multiplier.max(1.0);
    }
    // Clamped so a paused tab doesn't catch up in one frame.
    let want = rate * dt_secs.clamp(0.0, 0.1) + *carry;
    let shown = want.floor();
    *carry = want - shown;
    Tick::Show((visible + shown as usize).min(total))
}

/// One frame; `None` stops the loop. A failed `try_read`/`try_write` means
/// HistoryView unmounted while rAF still fires, so `anim_id` stays as is.
fn step(
    s: &mut TypewriterSignals,
    agent_id: &str,
    anim_id: u64,
    last: &mut f64,
    carry: &mut f64,
) -> Option<()> {
    if *s.anim_id.try_read().ok()? != Some(anim_id) {
        return None;
    }
    let total = s
        .stream_target
        .try_read()
        .ok()?
        .as_ref()
        .map(|t| t.chars().count());
    let Some(total) = total else {
        set_if_mounted(s.anim_id, None);
        return None;
    };
    let visible = *s.visible_len.try_read().ok()?;
    let live = s.streaming.try_read().ok()?.streams.contains_key(agent_id);
    let now = js_sys::Date::now();
    let dt_secs = (now - *last) / 1000.0;
    *last = now;
    let ui = s.ui.try_read().ok()?;
    let tick = advance(&ui, visible, total, live, dt_secs, carry);
    let at_bottom = s.is_at_bottom.try_read().map(|g| *g).unwrap_or(false);
    match tick {
        Tick::Stop => {}
        Tick::Snap => {
            set_if_mounted(s.visible_len, total);
            if at_bottom {
                set_if_mounted(s.needs_scroll, true);
            }
        }
        Tick::Show(next) => {
            if next != visible {
                *s.visible_len.try_write().ok()? = next;
                if at_bottom {
                    set_if_mounted(s.needs_scroll, true);
                }
            }
            return Some(());
        }
    }
    set_if_mounted(s.anim_id, None);
    None
}

#[cfg(test)]
mod tests {
    use super::Tick::{Show, Snap, Stop};
    use super::*;

    #[test]
    fn advance_paces_drains_and_stops() {
        // (enabled, rate, drain), visible, total, live, dt, carry in → out
        let cases = [
            ((true, 30.0, 3.0), 5, 5, false, 0.05, 0.0, Stop, 0.0),
            ((true, 30.0, 3.0), 9, 5, false, 0.05, 0.0, Stop, 0.0),
            ((false, 30.0, 3.0), 0, 5, true, 0.05, 0.0, Snap, 0.0),
            ((true, 30.0, 3.0), 5, 5, true, 0.05, 0.25, Show(5), 0.75),
            ((true, 100.0, 3.0), 0, 50, true, 0.05, 0.0, Show(5), 0.0),
            ((true, 100.0, 3.0), 0, 50, false, 0.05, 0.0, Show(15), 0.0),
            ((true, 100.0, 3.0), 0, 50, true, 5.0, 0.0, Show(10), 0.0),
            ((true, 100.0, 3.0), 0, 50, true, -1.0, 0.5, Show(0), 0.5),
            ((true, 10.0, 3.0), 0, 50, true, 0.05, 0.75, Show(1), 0.25),
            ((true, 100.0, 3.0), 48, 50, true, 0.1, 0.0, Show(50), 0.0),
            ((true, 0.0, 0.0), 0, 50, false, 0.1, 0.0, Show(0), 0.1),
        ];
        for ((enabled, rate, drain), visible, total, live, dt, carry_in, tick, carry_out) in cases {
            let ui = UiState {
                typewriter_enabled: enabled,
                typewriter_rate_cps: rate,
                typewriter_drain_multiplier: drain,
                ..UiState::default()
            };
            let mut carry = carry_in;
            let got = advance(&ui, visible, total, live, dt, &mut carry);
            let label = (enabled, rate, drain, visible, total, live, dt, carry_in);
            assert_eq!(got, tick, "{label:?}");
            assert!((carry - carry_out).abs() < 1e-9, "{label:?}: carry {carry}");
        }
    }
}

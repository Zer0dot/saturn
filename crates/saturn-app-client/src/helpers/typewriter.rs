//! Per-character typewriter rAF loop for the LLM streaming preview; runs at
//! `typewriter_rate_cps`, × `typewriter_drain_multiplier` after stream end.
//! Cancellation is generation-based (as in `camera_anim.rs`): the loop bails
//! when `anim_id_signal` no longer matches; callers cancel by writing `None`.
//! `visible_len` is a CHAR count, not a byte index — the render site must
//! convert to a byte boundary via `char_indices`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::prelude::*;
use wasm_bindgen::prelude::*;

use crate::models::{StreamingState, UiState};

type RafCallback = Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>>;

static NEXT_ANIM_ID: AtomicU64 = AtomicU64::new(1);

fn next_anim_id() -> u64 {
    NEXT_ANIM_ID.fetch_add(1, Ordering::Relaxed)
}

fn now_ms() -> f64 {
    js_sys::Date::now()
}

fn schedule_next(cb: &RafCallback) {
    if let Some(window) = web_sys::window() {
        if let Some(closure) = cb.borrow().as_ref() {
            let _ = window.request_animation_frame(closure.as_ref().unchecked_ref());
        }
    }
}

/// Signals the typewriter rAF loop reads/writes; Signals are `Copy`, so
/// passing by value hands out independent handles per field.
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
/// is `None`. Bails on cancel, cleared target, or caught-up+stream-gone,
/// leaving state for HistoryView's drain branch to clear atomically (no flash).
pub fn start_typewriter(signals: TypewriterSignals, agent_id: String) {
    let TypewriterSignals {
        streaming,
        ui,
        stream_target,
        mut visible_len,
        anim_id: mut anim_id_signal,
        mut needs_scroll,
        is_at_bottom,
    } = signals;
    let anim_id = next_anim_id();
    anim_id_signal.set(Some(anim_id));

    let last_tick = Rc::new(RefCell::new(now_ms()));
    let leftover = Rc::new(RefCell::new(0.0_f64));

    let cb: RafCallback = Rc::new(RefCell::new(None));
    let cb_inner = cb.clone();

    *cb.borrow_mut() = Some(Closure::new(move |_ts: f64| {
        // HistoryView-owned signals: unmount drops storage but rAF still fires.
        // try_read/try_write Err = orphaned loop → terminate cleanly.
        let bail = || {
            let _ = cb_inner.borrow_mut().take();
        };

        // Cancelled by a later call or by HistoryView's drain/reset path.
        match anim_id_signal.try_read() {
            Ok(guard) if *guard == Some(anim_id) => {}
            _ => {
                bail();
                return;
            }
        }

        // Target gone (drain branch finalized). Bail.
        let target_snapshot = match stream_target.try_read() {
            Ok(g) => g.clone(),
            Err(_) => {
                bail();
                return;
            }
        };
        let Some(target) = target_snapshot else {
            let _ = anim_id_signal.try_write().map(|mut g| *g = None);
            bail();
            return;
        };

        let total_chars = target.chars().count();
        let current_visible = match visible_len.try_read() {
            Ok(g) => *g,
            Err(_) => {
                bail();
                return;
            }
        };
        let stream_live = match streaming.try_read() {
            Ok(g) => g.streams.contains_key(&agent_id),
            Err(_) => {
                bail();
                return;
            }
        };

        // Caught up + stream done: bail; drain branch clears state, no flash.
        if current_visible >= total_chars && !stream_live {
            let _ = anim_id_signal.try_write().map(|mut g| *g = None);
            bail();
            return;
        }

        let (enabled, base_rate, drain_mult) = match ui.try_read() {
            Ok(g) => (
                g.typewriter_enabled,
                g.typewriter_rate_cps.max(1.0),
                g.typewriter_drain_multiplier.max(1.0),
            ),
            Err(_) => {
                bail();
                return;
            }
        };

        let at_bottom = is_at_bottom.try_read().map(|g| *g).unwrap_or(false);

        // Toggle flipped off mid-stream: snap to full text, clear, bail.
        if !enabled {
            let _ = visible_len.try_write().map(|mut g| *g = total_chars);
            if at_bottom {
                let _ = needs_scroll.try_write().map(|mut g| *g = true);
            }
            let _ = anim_id_signal.try_write().map(|mut g| *g = None);
            bail();
            return;
        }

        let rate = if stream_live {
            base_rate
        } else {
            base_rate * drain_mult
        };

        let now = now_ms();
        let mut last = last_tick.borrow_mut();
        let dt_secs = ((now - *last) / 1000.0).clamp(0.0, 0.1); // clamp paused-tab catch-up
        *last = now;
        drop(last);

        let mut carry = leftover.borrow_mut();
        let want = rate * dt_secs + *carry;
        let advance = want.floor();
        *carry = want - advance;
        drop(carry);

        let advance_n = advance as usize;
        let new_visible = (current_visible + advance_n).min(total_chars);

        if new_visible != current_visible {
            if visible_len
                .try_write()
                .map(|mut g| *g = new_visible)
                .is_err()
            {
                bail();
                return;
            }
            if at_bottom {
                let _ = needs_scroll.try_write().map(|mut g| *g = true);
            }
        }

        schedule_next(&cb_inner);
    }));

    schedule_next(&cb);
}

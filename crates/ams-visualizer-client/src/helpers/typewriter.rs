//! Per-character typewriter rendering for the LLM streaming preview.
//!
//! `start_typewriter(...)` spawns a `requestAnimationFrame` loop that advances
//! `visible_len` at `ui.typewriter_rate_cps` chars/sec while the SSE stream is
//! live, accelerating to `rate * ui.typewriter_drain_multiplier` once
//! `agent.stream_end` fires (detected as the agent's entry disappearing from
//! `StreamingState.streams`).
//!
//! Cancellation follows the generation-counter pattern from
//! `helpers/camera_anim.rs`: each call mints a fresh `anim_id`, writes it to
//! `anim_id_signal`, and the loop bails on each tick if the signal no longer
//! matches. Callers cancel by writing `None` (e.g. `HistoryView` does this on
//! agent-change reset and when the finalized history entry drains).
//!
//! `visible_len` is a **character count** (not byte index) so it works on
//! multi-byte UTF-8 cleanly. The render site is responsible for converting it
//! back to a safe byte boundary via `char_indices`.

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

/// Signals the typewriter rAF loop reads and writes. Bundled so callers
/// don't trip clippy's `too_many_arguments` and so the loop body can pattern-
/// destructure cleanly. Signals are `Copy`, so passing the struct by value
/// hands out independent handles per field.
pub struct TypewriterSignals {
    pub streaming: Signal<StreamingState>,
    pub ui: Signal<UiState>,
    pub stream_target: Signal<Option<String>>,
    pub visible_len: Signal<usize>,
    pub anim_id: Signal<Option<u64>>,
    pub needs_scroll: Signal<bool>,
    pub is_at_bottom: Signal<bool>,
}

/// Spawn the typewriter rAF loop for `agent_id`. Idempotent at the call site:
/// callers should only invoke when `*signals.anim_id.read() == None`.
///
/// The loop reads `stream_target` each tick (the full accumulated SSE text),
/// advances `visible_len` toward `target.chars().count()`, and bails when:
/// - `*anim_id.read() != Some(my_id)` (cancelled by caller), or
/// - `stream_target.read().is_none()` (drain branch cleared the target), or
/// - the cursor caught up AND `streaming.streams[agent_id]` is gone — the
///   loop exits but **does not clear** `stream_target`/`visible_len`. The
///   drain branch in `HistoryView` clears them atomically when the finalized
///   entry arrives, which keeps the bubble visible (showing the full text)
///   until the swap. If the loop cleared here, there'd be a one-frame gap
///   between bubble-vanishing and finalized-entry-appearing.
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
        // Cancelled by a later call or by HistoryView's drain/reset path.
        if *anim_id_signal.read() != Some(anim_id) {
            let _ = cb_inner.borrow_mut().take();
            return;
        }

        // Target gone (drain branch finalized). Bail; caller already cleared
        // visible_len.
        let target_snapshot = stream_target.read().clone();
        let Some(target) = target_snapshot else {
            anim_id_signal.set(None);
            let _ = cb_inner.borrow_mut().take();
            return;
        };

        let total_chars = target.chars().count();
        let current_visible = *visible_len.read();
        let stream_live = streaming.read().streams.contains_key(&agent_id);

        // Caught up + stream ended → bail but leave target/visible alone so
        // the bubble stays visible (with the full text) until the drain branch
        // swaps in the finalized entry. Clearing here would create a
        // bubble-vanish flash.
        if current_visible >= total_chars && !stream_live {
            anim_id_signal.set(None);
            let _ = cb_inner.borrow_mut().take();
            return;
        }

        let ui_r = ui.read();
        let enabled = ui_r.typewriter_enabled;
        let base_rate = ui_r.typewriter_rate_cps.max(1.0);
        let drain_mult = ui_r.typewriter_drain_multiplier.max(1.0);
        drop(ui_r);

        // Toggle flipped off mid-stream: snap to full text, clear, bail.
        if !enabled {
            visible_len.set(total_chars);
            if is_at_bottom() {
                needs_scroll.set(true);
            }
            anim_id_signal.set(None);
            let _ = cb_inner.borrow_mut().take();
            return;
        }

        let rate = if stream_live { base_rate } else { base_rate * drain_mult };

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
            visible_len.set(new_visible);
            if is_at_bottom() {
                needs_scroll.set(true);
            }
        }

        schedule_next(&cb_inner);
    }));

    schedule_next(&cb);
}

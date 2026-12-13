use super::history::History;
use crate::models::{HistoryEpoch, StreamingState, UiState};
use dioxus::prelude::*;

#[derive(Default, PartialEq)]
struct Typing {
    key: Option<(String, HistoryEpoch, u64)>,
    target: Option<String>,
    live: bool,
    visible: usize,
    carry: f64,
}
impl Typing {
    fn select(&mut self, key: (String, HistoryEpoch, u64), streams: &StreamingState) {
        // Existing text is already written. Animate only subsequent chunks.
        let target = streams.streams.get(&key.0).cloned();
        let live = target.is_some();
        self.observe(key, target, live, false);
    }

    fn observe(
        &mut self,
        key: (String, HistoryEpoch, u64),
        target: Option<String>,
        live: bool,
        enabled: bool,
    ) {
        if self.key.as_ref() != Some(&key)
            || !target
                .as_deref()
                .unwrap_or_default()
                .starts_with(self.target.as_deref().unwrap_or_default())
        {
            self.visible = 0;
            self.carry = 0.0;
        }
        self.key = Some(key);
        self.target = target;
        self.live = live;
        if !enabled {
            self.visible = self.target.as_deref().unwrap_or_default().chars().count();
        }
    }
    fn advance(&mut self, seconds: f64, ui: &UiState) -> bool {
        let total = self.target.as_deref().unwrap_or_default().chars().count();
        if self.visible >= total {
            return false;
        }
        let before = self.visible;
        if !ui.typewriter_enabled {
            self.visible = total;
        } else {
            self.carry += seconds.clamp(0.0, 0.1)
                * ui.typewriter_rate_cps.clamp(30.0, 1500.0)
                * if self.live {
                    1.0
                } else {
                    ui.typewriter_drain_multiplier.clamp(1.0, 10.0)
                };
            let count = self.carry.floor();
            self.carry -= count;
            self.visible = self.visible.saturating_add(count as usize).min(total);
        }
        self.visible != before
    }
    fn text(&self) -> Option<String> {
        self.target
            .as_ref()
            .map(|target| target.chars().take(self.visible).collect())
    }
}

pub(super) fn use_typing(
    history: History,
    streaming: Signal<StreamingState>,
) -> Signal<Option<String>> {
    let mut state = use_signal(Typing::default);
    let mut text = use_signal(|| None);
    let ui = use_context::<Signal<UiState>>();
    let selected = use_memo(move || {
        let view = history.view.read();
        (
            view.id.clone(),
            history.stream.read().epoch(&view.id),
            view.generation,
        )
    });
    let key = selected();
    if state.peek().key.as_ref() != Some(&key) {
        state.write().select(key, &streaming.peek());
        let target = state.peek().text();
        if *text.peek() != target {
            text.set(target);
        }
    }
    use_effect(move || {
        let view = history.view.read();
        let streams = streaming.read();
        let handoff = history.handoff.read();
        let enabled = ui.read().typewriter_enabled;
        let key = selected();
        let target = streams
            .streams
            .get(&view.id)
            .cloned()
            .or_else(|| handoff.text_for(&view.id).map(str::to_owned));
        state
            .write()
            .observe(key, target, streams.streams.contains_key(&view.id), enabled);
        let next = state.peek().text();
        if *text.peek() != next {
            text.set(next);
        }
    });
    use_future(move || async move {
        loop {
            gloo_timers::future::TimeoutFuture::new(16).await;
            if state.peek().target.is_none() {
                continue;
            }
            if state.write().advance(0.016, &ui.peek()) {
                text.set(state.peek().text());
            }
        }
    });
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(revision: u64) -> (String, HistoryEpoch, u64) {
        (
            "a".into(),
            HistoryEpoch {
                session: 1,
                revision,
            },
            1,
        )
    }
    #[test]
    fn unicode_rate_drain_and_disabled_toggle_use_live_preferences() {
        let mut state = Typing::default();
        let mut ui = UiState {
            typewriter_enabled: true,
            typewriter_rate_cps: 30.0,
            typewriter_drain_multiplier: 3.0,
            ..UiState::default()
        };
        state.observe(key(1), Some("界".repeat(100)), true, true);
        state.advance(0.1, &ui);
        assert_eq!(state.text().unwrap().chars().count(), 3);
        state.live = false;
        state.advance(0.1, &ui);
        assert_eq!(state.text().unwrap().chars().count(), 12);
        ui.typewriter_enabled = false;
        state.advance(0.01, &ui);
        assert_eq!(state.text().unwrap().chars().count(), 100);
    }
    #[test]
    fn returning_to_a_live_agent_skips_retyping_the_existing_answer() {
        let mut state = Typing::default();
        let mut streams = StreamingState::default();
        streams
            .streams
            .insert("a".into(), "already written 界".into());
        let mut b = key(1);
        b.0 = "b".into();
        state.select(b, &streams);
        assert_eq!(state.text(), None);
        state.select(key(1), &streams);
        assert_eq!(state.text().as_deref(), Some("already written 界"));
        state.observe(key(1), Some("already written 界!".into()), true, true);
        assert_eq!(state.text().as_deref(), Some("already written 界"));
    }

    #[test]
    fn selection_epoch_and_new_turn_cannot_reveal_previous_text() {
        let mut state = Typing::default();
        state.observe(key(1), Some("old text".into()), true, false);
        state.observe(key(2), Some("new".into()), true, true);
        assert_eq!(state.text(), Some("".into()));
        state.observe(key(2), None, false, true);
        assert_eq!(state.text(), None);
        state.observe(key(2), Some("later".into()), true, false);
        assert_eq!(state.text(), Some("later".into()));
    }
}

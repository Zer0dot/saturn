//! Preserve native UTF-16 selection and scroll when one textarea serves multiple drafts.
use std::collections::HashMap;

#[derive(Debug, PartialEq)]
struct Caret {
    start: u32,
    end: u32,
    direction: String,
    scroll: i32,
}

#[derive(Default)]
struct Carets {
    owner: Option<String>,
    saved: HashMap<String, Caret>,
}

impl Carets {
    fn switch(&mut self, next: Option<&str>, capture: impl FnOnce(&str) -> Option<Caret>) {
        if self.owner.as_deref() == next {
            return;
        }
        if let Some(owner) = self.owner.take() {
            if let Some(caret) = capture(&owner) {
                self.saved.insert(owner, caret);
            }
        }
        self.owner = next.map(str::to_owned);
    }

    fn restore(&mut self, owner: &str, empty: bool) -> Option<Caret> {
        if self.owner.as_deref() != Some(owner) {
            return None;
        }
        self.saved.remove(owner).filter(|_| !empty)
    }
}

#[cfg(target_arch = "wasm32")]
fn textarea(id: &str, owner: &str) -> Option<web_sys::HtmlTextAreaElement> {
    use wasm_bindgen::JsCast;
    let input = super::scroll::element(id)?;
    (input.get_attribute("data-composer-owner")? == owner).then(|| input.dyn_into().ok())?
}

#[cfg(target_arch = "wasm32")]
pub(super) fn use_caret(id: String, display: &super::ComposerDisplay) {
    use dioxus::prelude::*;
    // A priority echo temporarily hides the draft until delivery is confirmed.
    let owner = (display.phase != super::ComposerPhase::Delivering)
        .then_some(display.height_owner.as_str());
    let mut carets = use_hook(|| CopyValue::new(Carets::default()));
    carets.write().switch(owner, |previous| {
        let input = textarea(&id, previous)?;
        if input.text_length() == 0 {
            return None;
        }
        Some(Caret {
            start: input.selection_start().ok()??,
            end: input.selection_end().ok()??,
            direction: input.selection_direction().ok()??,
            scroll: input.scroll_top(),
        })
    });
    let owner = owner.map(str::to_owned);
    use_effect(use_reactive((&owner,), move |(owner,)| {
        let Some(owner) = owner else { return };
        let Some(input) = textarea(&id, &owner) else {
            return;
        };
        let Some(caret) = carets.write().restore(&owner, input.text_length() == 0) else {
            return;
        };
        let _ = input.set_selection_range_with_direction(caret.start, caret.end, &caret.direction);
        input.set_scroll_top(caret.scroll);
        super::commands::sync_scroll(&id);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection() -> Caret {
        Caret {
            start: 2,
            end: 5,
            direction: "backward".into(),
            scroll: 31,
        }
    }

    #[test]
    fn chat_switch_restores_only_the_returning_drafts_selection() {
        let mut carets = Carets::default();
        carets.switch(Some("1:a"), |_| unreachable!());
        carets.switch(Some("1:a"), |_| {
            panic!("typing must not touch the selection")
        });
        carets.switch(Some("1:b"), |_| Some(selection()));
        assert_eq!(carets.restore("1:b", false), None);
        assert_eq!(carets.restore("1:a", false), None);
        carets.switch(Some("1:a"), |_| None);
        assert_eq!(carets.restore("1:a", false), Some(selection()));
    }

    #[test]
    fn failed_priority_send_restores_selection_but_confirmed_send_forgets_it() {
        let mut carets = Carets::default();
        carets.switch(Some("a"), |_| None);
        for confirmed in [false, true] {
            carets.switch(None, |_| Some(selection()));
            carets.switch(Some("a"), |_| unreachable!());
            assert_eq!(carets.restore("a", confirmed), (!confirmed).then(selection));
            assert_eq!(carets.restore("a", false), None);
        }
    }
}

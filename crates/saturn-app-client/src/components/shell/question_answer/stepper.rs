use crate::models::SubQuestion;

/// A sub-question is answered once its trimmed answer is non-empty.
pub(crate) fn is_answered(answer: &str) -> bool {
    !answer.trim().is_empty()
}

/// The next unanswered question after `current`, wrapping around; `None` once
/// every sub-question is answered and the batch should submit.
pub(crate) fn next_open_question(answers: &[String], current: usize) -> Option<usize> {
    // An empty batch is never complete, so it can never submit.
    if !answers.is_empty() && answers.iter().all(|a| is_answered(a)) {
        return None;
    }
    let n = answers.len();
    let next = (1..=n)
        .map(|off| (current + off) % n)
        .find(|&i| !is_answered(&answers[i]));
    Some(next.unwrap_or(current))
}

/// A key the batch stepper owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepperKey {
    PrevQuestion,
    NextQuestion,
    HighlightUp,
    HighlightDown,
    Select,
}

/// The key the stepper owns. Editable focus yields to the caret; Enter yields
/// to a focused control that is not an option slot. A claimed key (default
/// already prevented) is dead: the press that committed an answer must not
/// replay.
pub(crate) fn stepper_key_outcome(
    key: &str,
    editable: bool,
    is_option_question: bool,
    enter_targets_slot: bool,
    claimed: bool,
) -> Option<StepperKey> {
    if editable || claimed {
        return None;
    }
    match key {
        "ArrowLeft" => Some(StepperKey::PrevQuestion),
        "ArrowRight" => Some(StepperKey::NextQuestion),
        "ArrowUp" if is_option_question => Some(StepperKey::HighlightUp),
        "ArrowDown" if is_option_question => Some(StepperKey::HighlightDown),
        "Enter" if is_option_question && enter_targets_slot => Some(StepperKey::Select),
        _ => None,
    }
}

/// What this stepper does with a key it owns. Several steppers mount at once,
/// so only the focused one acts, or with focus on `<body>` the lone one on
/// screen. A focused form prevents even off screen: its focused option button
/// would still activate natively. Auto-repeat is prevented but never acts: a
/// held Enter would otherwise re-click the focused option.
pub(crate) fn stepper_key_gate(
    is_repeat: bool,
    on_screen: bool,
    focus_at_body: bool,
    focus_inside: bool,
    visible_steppers: impl FnOnce() -> usize,
) -> KeyOutcome {
    let owns = on_screen
        && if focus_at_body {
            visible_steppers() == 1
        } else {
            focus_inside
        };
    KeyOutcome {
        prevent: focus_inside || owns,
        act: owns && !is_repeat,
    }
}

/// Keyboard/mouse slots for an option question: each option plus the trailing
/// "Other" free-text slot. Zero for text questions (nothing to highlight).
pub(crate) fn option_slot_count(n_options: usize) -> usize {
    if n_options == 0 {
        0
    } else {
        n_options + 1
    }
}

/// An answer typed via "Other": non-empty and, trimmed, not one of the options.
pub(crate) fn is_other_answer(answer: &str, options: &[String]) -> bool {
    let t = answer.trim();
    !t.is_empty() && !options.iter().any(|o| o.trim() == t)
}

/// Where the highlight lands when a question becomes visible: its selected
/// option, the "Other" slot for a custom answer, else the first option.
pub(crate) fn default_highlight(options: &[String], answer: &str) -> usize {
    if let Some(i) = options.iter().position(|o| o.trim() == answer.trim()) {
        return i;
    }
    if is_other_answer(answer, options) {
        options.len()
    } else {
        0
    }
}

/// Whether the free-text answer box is visible: always for text questions,
/// else only once "Other" was opened or the answer is already custom.
pub(crate) fn free_text_visible(
    n_options: usize,
    other_open: bool,
    answer_is_custom: bool,
) -> bool {
    n_options == 0 || other_open || answer_is_custom
}

/// The highlight outlives a question switch, so a stale "Other" slot must
/// never select past the live question's slots.
pub(crate) fn clamp_highlight(highlighted: usize, slots: usize) -> usize {
    highlighted.min(slots.saturating_sub(1))
}

/// Where real DOM focus belongs: the keyboard highlight IS the browser focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusTarget {
    FreeText,
    Slot(usize),
    None,
}

/// The free-text box when it is showing and the highlight sits off the real
/// options, else the highlighted option button; nothing without either.
pub(crate) fn focus_target(
    n_options: usize,
    highlighted: usize,
    free_text_shown: bool,
) -> FocusTarget {
    if free_text_shown && highlighted >= n_options {
        FocusTarget::FreeText
    } else if n_options > 0 {
        FocusTarget::Slot(clamp_highlight(highlighted, option_slot_count(n_options)))
    } else {
        FocusTarget::None
    }
}

/// On-screen test for a surface: area, and overlap with the viewport. A closed
/// popover and the agent drawer parked at `translateX(100%)` stay mounted.
pub(crate) fn rect_on_screen(
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    viewport_w: f64,
    viewport_h: f64,
) -> bool {
    right > left
        && bottom > top
        && right > 0.0
        && bottom > 0.0
        && left < viewport_w
        && top < viewport_h
}

/// A keydown's two independent effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyOutcome {
    pub prevent: bool,
    pub act: bool,
}

/// Whether a keydown originated in a text field, judged on the event TARGET:
/// focus can move mid-dispatch when a committing textarea unmounts, so the
/// active element (the fallback for element-less events) must never win.
pub(crate) fn editable_key_origin(target_tag: Option<&str>, focus_tag: Option<&str>) -> bool {
    target_tag
        .or(focus_tag)
        .is_some_and(|t| t.eq_ignore_ascii_case("input") || t.eq_ignore_ascii_case("textarea"))
}

/// Answer-box Enter decision. Shift keeps the newline; auto-repeat, an empty
/// answer and an in-flight send suppress it without committing.
pub(crate) fn enter_outcome(
    shift: bool,
    is_repeat: bool,
    empty: bool,
    sending: bool,
) -> KeyOutcome {
    KeyOutcome {
        prevent: !shift,
        act: !shift && !is_repeat && !empty && !sending,
    }
}

/// Live state of one batch stepper, in one record so the once-registered
/// window listener acts on the current batch after a component-reuse swap.
#[derive(Clone, Debug, Default)]
pub(crate) struct Batch {
    pub agent_id: String,
    pub callback_id: String,
    pub subs: Vec<SubQuestion>,
    pub answers: Vec<String>,
    pub current: usize,
    /// Per-question "Other" expansion.
    pub other_open: Vec<bool>,
    pub highlighted: usize,
    /// The question `highlighted` was seeded for.
    pub hl_question: usize,
    /// Focus request from a user step; never set on mount, so a surface can't
    /// steal focus.
    pub focus_pending: bool,
}

impl Batch {
    pub fn new(agent_id: String, callback_id: String, subs: Vec<SubQuestion>) -> Self {
        let n = subs.len();
        Self {
            agent_id,
            callback_id,
            subs,
            answers: vec![String::new(); n],
            other_open: vec![false; n],
            hl_question: usize::MAX,
            ..Self::default()
        }
    }

    pub fn options(&self) -> &[String] {
        self.subs
            .get(self.current)
            .map_or(&[], |q| q.options.as_slice())
    }

    fn answer(&self) -> &str {
        self.answers.get(self.current).map_or("", String::as_str)
    }

    pub fn step_to(&mut self, question: usize) {
        self.current = question;
        self.focus_pending = true;
    }

    /// Step to the next open question; true once the batch should submit.
    pub fn advance(&mut self) -> bool {
        match next_open_question(&self.answers, self.current) {
            Some(next) => {
                self.step_to(next);
                false
            }
            None => true,
        }
    }

    /// Commit slot `index`; true when the caller should advance. The "Other"
    /// slot opens the free-text box, except keyboard Enter on a custom answer,
    /// which advances like a real option.
    pub fn select(&mut self, index: usize, via_keyboard: bool) -> bool {
        let c = self.current;
        let options = self.options();
        if !options.is_empty() && index >= options.len() {
            if via_keyboard && is_other_answer(self.answer(), options) {
                return true;
            }
            if let Some(open) = self.other_open.get_mut(c) {
                *open = true;
            }
            // A reused box skips `onmounted`, so the focus effect focuses it.
            self.focus_pending = true;
            return false;
        }
        let Some(option) = options.get(index).cloned() else {
            return false;
        };
        if let Some(open) = self.other_open.get_mut(c) {
            *open = false;
        }
        if let Some(answer) = self.answers.get_mut(c) {
            *answer = option;
        }
        true
    }

    /// Apply an owned key; returns the slot Enter selects. Navigation clamps
    /// at both ends, no wrap.
    pub fn on_key(&mut self, key: StepperKey) -> Option<usize> {
        let slots = option_slot_count(self.options().len());
        let hl = clamp_highlight(self.highlighted, slots);
        match key {
            StepperKey::PrevQuestion => self.current = self.current.saturating_sub(1),
            StepperKey::NextQuestion => {
                self.current = (self.current + 1).min(self.answers.len().saturating_sub(1));
            }
            StepperKey::HighlightUp if hl > 0 => {
                self.highlighted = self.highlighted.saturating_sub(1);
            }
            StepperKey::HighlightDown if hl + 1 < slots => {
                self.highlighted = (self.highlighted + 1).min(slots - 1);
            }
            StepperKey::Select if slots > 0 => return Some(hl),
            _ => return None,
        }
        self.focus_pending = true;
        None
    }

    /// Where focus belongs for the current question.
    pub fn focus_target(&self) -> FocusTarget {
        let options = self.options();
        let other_open = self.other_open.get(self.current).copied();
        let free_shown = free_text_visible(
            options.len(),
            other_open.unwrap_or(false),
            is_other_answer(self.answer(), options),
        );
        focus_target(options.len(), self.highlighted, free_shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn batch(options: &[&[&str]]) -> Batch {
        let subs = options
            .iter()
            .enumerate()
            .map(|(i, opts)| SubQuestion {
                question: format!("Q{i}"),
                options: answers(opts),
            })
            .collect();
        Batch::new("agent".into(), "cb".into(), subs)
    }

    #[test]
    fn whitespace_only_answers_count_as_unanswered() {
        for (answer, answered) in [("yes", true), ("", false), ("  ", false)] {
            assert_eq!(is_answered(answer), answered, "{answer:?}");
        }
    }

    #[test]
    fn next_open_question_wraps_to_gaps_and_submits_only_when_complete() {
        let cases: &[(&[&str], usize, Option<usize>)] = &[
            (&["x", "", ""], 0, Some(1)),
            (&["", "y", "z"], 2, Some(0)),
            (&["x", "", "z"], 2, Some(1)),
            (&["a", "   "], 0, Some(1)),
            (&["x", "y", "z"], 2, None),
            // An empty batch never submits.
            (&[], 0, Some(0)),
        ];
        for (items, current, next) in cases {
            assert_eq!(
                next_open_question(&answers(items), *current),
                *next,
                "{items:?} from {current}"
            );
        }
    }

    #[test]
    fn stepper_key_ownership_and_actions() {
        use StepperKey::*;
        // (key, editable, option question, enter targets slot) -> owned action
        let cases = [
            ("ArrowLeft", false, false, false, Some(PrevQuestion)),
            ("ArrowRight", false, true, false, Some(NextQuestion)),
            ("ArrowUp", false, true, true, Some(HighlightUp)),
            ("ArrowDown", false, true, false, Some(HighlightDown)),
            ("Enter", false, true, true, Some(Select)),
            // Enter yields to a focused chip/Next/Dismiss.
            ("Enter", false, true, false, None),
            // Text questions: the answer box owns Up/Down/Enter.
            ("Enter", false, false, true, None),
            ("ArrowDown", false, false, true, None),
            // Typing owns every key so the caret moves.
            ("Enter", true, true, true, None),
            ("ArrowLeft", true, false, false, None),
            ("ArrowRight", true, true, true, None),
            ("a", false, true, true, None),
        ];
        for (key, editable, option, slot, want) in cases {
            let got = stepper_key_outcome(key, editable, option, slot, false);
            assert_eq!(got, want, "{key} {editable}");
        }
    }

    #[test]
    fn a_claimed_keydown_never_acts_again() {
        // The Enter that committed an "Other" answer must not re-enter via the
        // window listener and auto-pick the next default.
        for key in ["Enter", "ArrowDown"] {
            assert_eq!(stepper_key_outcome(key, false, true, true, true), None);
        }
    }

    #[test]
    fn only_the_focused_or_lone_on_screen_stepper_acts() {
        // (repeat, on screen, focus at body, focus inside, visible) -> (prevent, act)
        let cases = [
            ((false, true, false, true, 3), (true, true)),
            ((false, true, false, false, 3), (false, false)),
            ((false, true, true, false, 1), (true, true)),
            ((false, true, true, false, 2), (false, false)),
            ((false, true, true, false, 0), (false, false)),
            // An off-screen form also counts one visible sibling; its own
            // visibility gate is what excludes it.
            ((false, false, true, false, 1), (false, false)),
            // A parked drawer doesn't blur: its focused option would still
            // activate natively on Enter, walking the batch out of sight.
            ((false, false, false, true, 1), (true, false)),
            // A held key is still prevented but never acts.
            ((true, true, false, true, 1), (true, false)),
            ((true, true, true, false, 1), (true, false)),
        ];
        for ((repeat, on_screen, body, inside, visible), (prevent, act)) in cases {
            let counted = std::cell::Cell::new(false);
            let got = stepper_key_gate(repeat, on_screen, body, inside, || {
                counted.set(true);
                visible
            });
            let row = format!("{repeat} {on_screen} {body} {inside} {visible}");
            assert_eq!(got, KeyOutcome { prevent, act }, "{row}");
            // Counting steppers costs layout: only a body-focused, on-screen
            // stepper may pay it.
            assert_eq!(counted.get(), on_screen && body, "{row}");
        }
    }

    #[test]
    fn option_slot_count_appends_other_only_for_option_questions() {
        assert_eq!(option_slot_count(0), 0);
        assert_eq!(option_slot_count(1), 2);
        assert_eq!(option_slot_count(3), 4);
    }

    #[test]
    fn is_other_answer_only_for_non_empty_off_menu_text() {
        let opts = answers(&["red", "blue"]);
        for (answer, other) in [
            ("", false),
            ("   ", false),
            ("red", false),
            (" red ", false),
            ("chartreuse", true),
        ] {
            assert_eq!(is_other_answer(answer, &opts), other, "{answer:?}");
        }
    }

    #[test]
    fn default_highlight_prefers_selection_then_other_then_first() {
        let opts = answers(&["red", "blue"]);
        for (answer, slot) in [("blue", 1), (" blue ", 1), ("chartreuse", 2), ("", 0)] {
            assert_eq!(default_highlight(&opts, answer), slot, "{answer:?}");
        }
    }

    #[test]
    fn free_text_box_gated_behind_other_on_option_questions() {
        assert!(free_text_visible(0, false, false));
        assert!(!free_text_visible(3, false, false));
        assert!(free_text_visible(3, true, false));
        assert!(free_text_visible(3, false, true));
    }

    #[test]
    fn clamp_highlight_pins_a_stale_slot_to_the_live_question() {
        assert_eq!(clamp_highlight(4, 3), 2);
        assert_eq!(clamp_highlight(1, 3), 1);
        assert_eq!(clamp_highlight(4, 0), 0);
    }

    #[test]
    fn focus_target_follows_the_highlight_across_slot_kinds() {
        let cases = [
            ((3, 1, false), FocusTarget::Slot(1)),
            // "Other" highlighted: the dashed button until its box opens.
            ((3, 3, false), FocusTarget::Slot(3)),
            ((3, 3, true), FocusTarget::FreeText),
            ((3, 1, true), FocusTarget::Slot(1)),
            ((0, 0, true), FocusTarget::FreeText),
            ((2, 9, false), FocusTarget::Slot(2)),
            ((0, 0, false), FocusTarget::None),
        ];
        for ((n, hl, shown), want) in cases {
            assert_eq!(focus_target(n, hl, shown), want, "{n} {hl} {shown}");
        }
    }

    #[test]
    fn parked_surface_is_offscreen_despite_being_laid_out() {
        let (w, h) = (1440.0, 900.0);
        let cases = [
            // The agent drawer parked at translateX(100%), and on screen.
            ((1440.0, 0.0, 1840.0, 900.0), false),
            ((1040.0, 0.0, 1440.0, 900.0), true),
            // Parked off the left edge, and pushed below the fold.
            ((-400.0, 0.0, 0.0, 900.0), false),
            ((10.0, 900.0, 300.0, 1200.0), false),
            // Collapsed: display:none, zero height, zero width.
            ((0.0, 0.0, 0.0, 0.0), false),
            ((10.0, 40.0, 300.0, 40.0), false),
            ((10.0, 40.0, 10.0, 300.0), false),
            // Scrolled fully above the fold, and partly off the top.
            ((10.0, -300.0, 300.0, 0.0), false),
            ((10.0, -50.0, 300.0, 40.0), true),
        ];
        for ((l, t, r, b), on) in cases {
            assert_eq!(rect_on_screen(l, t, r, b, w, h), on, "{l} {t} {r} {b}");
        }
    }

    #[test]
    fn editable_is_judged_on_the_event_target_not_focus() {
        let cases = [
            // The committing textarea unmounted mid-dispatch; focus moved on.
            ((Some("TEXTAREA"), Some("BUTTON")), true),
            ((Some("INPUT"), None), true),
            ((Some("BUTTON"), Some("TEXTAREA")), false),
            ((Some("BODY"), Some("TEXTAREA")), false),
            // Element-less events fall back to the focused element.
            ((None, Some("textarea")), true),
            ((None, Some("div")), false),
            ((None, None), false),
        ];
        for ((target, focus), editable) in cases {
            assert_eq!(editable_key_origin(target, focus), editable, "{target:?}");
        }
    }

    #[test]
    fn answer_box_enter_commits_once_per_deliberate_press() {
        // (shift, repeat, empty, sending) -> (prevent, act)
        let cases = [
            ((false, false, false, false), (true, true)),
            // Held Enter still suppresses the newline but never commits again.
            ((false, true, false, false), (true, false)),
            ((true, false, false, false), (false, false)),
            ((false, false, true, false), (true, false)),
            ((false, false, false, true), (true, false)),
        ];
        for ((shift, repeat, empty, sending), (prevent, act)) in cases {
            assert_eq!(
                enter_outcome(shift, repeat, empty, sending),
                KeyOutcome { prevent, act }
            );
        }
    }

    #[test]
    fn arrows_navigate_freely_and_clamp_at_both_ends() {
        let mut b = batch(&[&[], &[], &[], &[]]);
        for (key, from, to) in [
            (StepperKey::PrevQuestion, 3, 2),
            (StepperKey::PrevQuestion, 1, 0),
            (StepperKey::PrevQuestion, 0, 0),
            (StepperKey::NextQuestion, 0, 1),
            (StepperKey::NextQuestion, 2, 3),
            (StepperKey::NextQuestion, 3, 3),
        ] {
            b.current = from;
            b.focus_pending = false;
            assert_eq!(b.on_key(key), None);
            assert_eq!((b.current, b.focus_pending), (to, true), "{key:?} {from}");
        }
    }

    #[test]
    fn option_keys_move_the_highlight_through_other_and_clamp() {
        let mut b = batch(&[&["a", "b"], &[]]);
        // (key, from, moved to) with three slots: a, b, Other.
        for (key, from, to) in [
            (StepperKey::HighlightDown, 0, Some(1)),
            (StepperKey::HighlightDown, 1, Some(2)),
            (StepperKey::HighlightDown, 2, None),
            (StepperKey::HighlightUp, 2, Some(1)),
            (StepperKey::HighlightUp, 0, None),
        ] {
            b.highlighted = from;
            b.focus_pending = false;
            assert_eq!(b.on_key(key), None);
            assert_eq!(b.highlighted, to.unwrap_or(from), "{key:?} {from}");
            assert_eq!(b.focus_pending, to.is_some());
        }
        b.highlighted = 2;
        assert_eq!(b.on_key(StepperKey::Select), Some(2));
        // A stale highlight clamps to the live question's slots.
        b.highlighted = 9;
        assert_eq!(b.on_key(StepperKey::Select), Some(2));
        // Zero options can't be highlighted or selected.
        b.current = 1;
        for key in [StepperKey::HighlightDown, StepperKey::Select] {
            assert_eq!(b.on_key(key), None);
            assert_eq!(b.highlighted, 9);
        }
    }

    #[test]
    fn selecting_an_option_commits_it_and_collapses_other() {
        let mut b = batch(&[&["red", "blue"], &[]]);
        b.other_open[0] = true;
        assert!(b.select(1, false));
        assert_eq!(b.answers[0], "blue");
        assert!(!b.other_open[0]);
        // A text question has no option to commit.
        b.current = 1;
        assert!(!b.select(0, false));
        assert_eq!(b.answers[1], "");
    }

    #[test]
    fn other_slot_advances_only_on_keyboard_with_custom_answer() {
        for (via_keyboard, custom, advances) in [
            (true, true, true),
            (true, false, false),
            (false, true, false),
            (false, false, false),
        ] {
            let mut b = batch(&[&["red"], &[]]);
            b.answers[0] = if custom { "chartreuse" } else { "" }.into();
            assert_eq!(b.select(1, via_keyboard), advances);
            assert_eq!(b.other_open[0], !advances, "{via_keyboard} {custom}");
            assert_eq!(b.focus_pending, !advances);
        }
    }

    #[test]
    fn advance_steps_to_the_next_gap_then_reports_completion() {
        let mut b = batch(&[&[], &[], &[]]);
        b.answers = answers(&["x", "", ""]);
        assert!(!b.advance());
        assert_eq!((b.current, b.focus_pending), (1, true));
        b.answers = answers(&["x", "y", "z"]);
        b.focus_pending = false;
        assert!(b.advance());
        assert_eq!((b.current, b.focus_pending), (1, false));
    }

    #[test]
    fn focus_target_reads_the_current_question() {
        let mut b = batch(&[&["red", "blue"], &[]]);
        b.highlighted = 2;
        assert_eq!(b.focus_target(), FocusTarget::Slot(2));
        b.other_open[0] = true;
        assert_eq!(b.focus_target(), FocusTarget::FreeText);
        b.current = 1;
        b.highlighted = 0;
        assert_eq!(b.focus_target(), FocusTarget::FreeText);
    }
}

/// Per-chip "answered" state: checked once its sub-question holds a
/// non-empty (trimmed) answer.
pub(crate) fn chip_checked(answers: &[String]) -> Vec<bool> {
    answers.iter().map(|a| !a.trim().is_empty()).collect()
}

/// Every sub-question has a non-empty answer — the gate for submitting the batch.
pub(crate) fn all_answered(answers: &[String]) -> bool {
    !answers.is_empty() && answers.iter().all(|a| !a.trim().is_empty())
}

/// Outcome of answering the question at `current`. `all_done` means the whole
/// batch is answered and the caller should submit; otherwise advance to `next`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StepAdvance {
    /// Index to show next; equals `current` when nothing is left unanswered.
    pub next: usize,
    /// True once every sub-question has a non-empty answer.
    pub all_done: bool,
}

/// Pick the next unanswered question, scanning forward from `current` with
/// wrap-around to the nearest still-open one. Signals completion when none remain.
pub(crate) fn advance_after_answer(answers: &[String], current: usize) -> StepAdvance {
    if all_answered(answers) {
        return StepAdvance {
            next: current,
            all_done: true,
        };
    }
    let n = answers.len();
    let next = (1..=n)
        .map(|off| (current + off) % n)
        .find(|&i| answers[i].trim().is_empty())
        .unwrap_or(current);
    StepAdvance {
        next,
        all_done: false,
    }
}

/// Previous question for Left-arrow nav. Free movement regardless of answered
/// state, clamped at the first question (no wrap).
pub(crate) fn nav_prev(current: usize) -> usize {
    current.saturating_sub(1)
}

/// Next question for Right-arrow nav. Free movement regardless of answered
/// state, clamped at the last question (no wrap).
pub(crate) fn nav_next(len: usize, current: usize) -> usize {
    let last = len.saturating_sub(1);
    (current + 1).min(last)
}

/// What a keydown should do to the batch stepper. Only Left/Right navigate,
/// and only outside an editable field (where arrows move the caret instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArrowNav {
    Prev,
    Next,
    Ignore,
}

/// Editable focus always yields `Ignore` so the caret moves; otherwise
/// Left/Right map to `Prev`/`Next`.
pub(crate) fn arrow_nav_decision(key: &str, editable: bool) -> ArrowNav {
    if editable {
        return ArrowNav::Ignore;
    }
    match key {
        "ArrowLeft" => ArrowNav::Prev,
        "ArrowRight" => ArrowNav::Next,
        _ => ArrowNav::Ignore,
    }
}

/// What a keydown should do to the option list of the CURRENT batch question.
/// Complements `arrow_nav_decision` (Left/Right question nav): Up/Down move the
/// highlight and Enter selects, only for option questions outside an editable field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionKeyAction {
    MovePrev,
    MoveNext,
    Select,
    Ignore,
}

/// Decide what a keydown does to the highlighted option. `Ignore` while typing,
/// on a text question, or with no options. Up/Down map to `MovePrev`/`MoveNext`,
/// clamped (no wrap) at the ends; Enter is always `Select`.
pub(crate) fn option_key_decision(
    key: &str,
    n_options: usize,
    highlighted: usize,
    editable: bool,
    is_option_question: bool,
) -> OptionKeyAction {
    if editable || !is_option_question || n_options == 0 {
        return OptionKeyAction::Ignore;
    }
    match key {
        "ArrowUp" => {
            if highlighted == 0 {
                OptionKeyAction::Ignore
            } else {
                OptionKeyAction::MovePrev
            }
        }
        "ArrowDown" => {
            if highlighted + 1 >= n_options {
                OptionKeyAction::Ignore
            } else {
                OptionKeyAction::MoveNext
            }
        }
        "Enter" => OptionKeyAction::Select,
        _ => OptionKeyAction::Ignore,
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

/// Whether activating the "Other" slot advances instead of opening the box:
/// keyboard Enter on an already-custom answer gets real-option Enter parity;
/// a mouse click always opens the box to edit.
pub(crate) fn other_slot_advances(via_keyboard: bool, answer_is_custom: bool) -> bool {
    via_keyboard && answer_is_custom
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

/// Clamp a highlight to the live question's slots. The index outlives a
/// question switch, so a stale "Other" slot must never select here.
pub(crate) fn clamp_highlight(highlighted: usize, slots: usize) -> usize {
    highlighted.min(slots.saturating_sub(1))
}

/// Where real DOM focus belongs for the visible question: the keyboard
/// highlight IS the browser's focus, never a painted ring on its own.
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

/// Whether this instance's window keydown listener should act.
pub(crate) fn stepper_keys_enabled(surface_visible: bool, owns_focus: bool) -> bool {
    surface_visible && owns_focus
}

/// Which batched stepper a keydown belongs to: the one holding focus, or — with
/// focus resting on `<body>` — the only one on screen. Several mount at once (a
/// panel card per batched ask, plus the composer takeover) holding separate
/// answers, so two must never answer one keypress together. The lone-stepper
/// branch is only sound alongside this instance's own visibility gate.
pub(crate) fn stepper_owns_focus(
    focus_at_body: bool,
    focus_inside_root: bool,
    visible_steppers: usize,
) -> bool {
    if focus_at_body {
        visible_steppers == 1
    } else {
        focus_inside_root
    }
}

/// Whether to suppress a key's default action. A form holding focus suppresses
/// even off screen: its focused option button still activates natively.
pub(crate) fn suppress_default(
    owns_key: bool,
    focus_inside_root: bool,
    keys_enabled: bool,
) -> bool {
    owns_key && (focus_inside_root || keys_enabled)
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

/// Keys the stepper consumes. Editable focus yields to the caret; Enter yields
/// to any focused control that is not an option slot (chip, Next, Dismiss).
pub(crate) fn stepper_owns_key(
    key: &str,
    editable: bool,
    is_option_question: bool,
    enter_targets_slot: bool,
) -> bool {
    if editable {
        return false;
    }
    match key {
        "ArrowLeft" | "ArrowRight" => true,
        "ArrowUp" | "ArrowDown" => is_option_question,
        "Enter" => is_option_question && enter_targets_slot,
        _ => false,
    }
}

/// A keydown's two independent effects. Auto-repeat still suppresses the
/// default while never acting: applying `prevent` only when `act` holds would
/// let a held Enter insert newlines and natively re-click the focused option.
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

/// Window-listener decision: the stepper prevents every key it owns, and acts
/// on all but auto-repeat. A claimed key (default already prevented by an
/// earlier handler) is dead here: re-renders run between listeners, so the
/// press that committed an answer must not replay against the next question.
pub(crate) fn stepper_key_outcome(
    key: &str,
    editable: bool,
    is_option_question: bool,
    enter_targets_slot: bool,
    is_repeat: bool,
    claimed: bool,
) -> KeyOutcome {
    if claimed {
        return KeyOutcome {
            prevent: false,
            act: false,
        };
    }
    let owns = stepper_owns_key(key, editable, is_option_question, enter_targets_slot);
    KeyOutcome {
        prevent: owns,
        act: owns && !is_repeat,
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn answers(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn chip_checked_flips_on_non_empty_answer() {
        let a = answers(&["yes", "", "  ", "no"]);
        // Whitespace-only counts as unanswered; only real text checks the chip.
        assert_eq!(chip_checked(&a), vec![true, false, false, true]);
    }

    #[test]
    fn all_answered_only_when_every_slot_filled() {
        assert!(!all_answered(&answers(&["a", ""])));
        assert!(!all_answered(&answers(&["a", "   "])));
        assert!(all_answered(&answers(&["a", "b"])));
        // An empty batch is never "answered" (guards a spurious submit).
        assert!(!all_answered(&[]));
    }

    #[test]
    fn advance_steps_to_next_open_question() {
        let a = answers(&["x", "", ""]);
        assert_eq!(
            advance_after_answer(&a, 0),
            StepAdvance {
                next: 1,
                all_done: false
            }
        );
    }

    #[test]
    fn advance_signals_done_only_after_last_answer() {
        let a = answers(&["x", "y", "z"]);
        assert_eq!(
            advance_after_answer(&a, 2),
            StepAdvance {
                next: 2,
                all_done: true
            }
        );
    }

    #[test]
    fn advance_wraps_back_to_an_earlier_gap() {
        let a = answers(&["", "y", "z"]);
        assert_eq!(
            advance_after_answer(&a, 2),
            StepAdvance {
                next: 0,
                all_done: false
            }
        );
    }

    #[test]
    fn enter_advances_mid_batch_but_submits_on_the_final_gap() {
        // Enter routes through `advance_after_answer` (same path as the button).
        let mid = answers(&["x", "", ""]);
        assert_eq!(
            advance_after_answer(&mid, 0),
            StepAdvance {
                next: 1,
                all_done: false
            }
        );
        let last = answers(&["x", "y", "z"]);
        assert!(advance_after_answer(&last, 2).all_done);
    }

    #[test]
    fn nav_prev_moves_one_left_regardless_of_answered_state() {
        // Free movement: Left steps to the adjacent index even when unanswered.
        assert_eq!(nav_prev(3), 2);
        assert_eq!(nav_prev(1), 0);
        // From the first question Left clamps — stay at 0, no wrap.
        assert_eq!(nav_prev(0), 0);
    }

    #[test]
    fn nav_next_moves_one_right_regardless_of_answered_state() {
        // Free movement: Right can land on an unanswered question.
        assert_eq!(nav_next(4, 0), 1);
        assert_eq!(nav_next(4, 2), 3);
        // From the last question Right clamps — stay at n-1, no wrap.
        assert_eq!(nav_next(4, 3), 3);
    }

    #[test]
    fn arrow_nav_navigates_outside_editable_fields() {
        assert_eq!(arrow_nav_decision("ArrowLeft", false), ArrowNav::Prev);
        assert_eq!(arrow_nav_decision("ArrowRight", false), ArrowNav::Next);
    }

    #[test]
    fn arrow_nav_ignored_while_typing_in_a_field() {
        // Editable focus → ignore so the caret moves instead of the question.
        assert_eq!(arrow_nav_decision("ArrowLeft", true), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("ArrowRight", true), ArrowNav::Ignore);
    }

    #[test]
    fn arrow_nav_ignores_non_horizontal_keys() {
        // Only Left/Right navigate; Up/Down and other keys are no-ops.
        assert_eq!(arrow_nav_decision("ArrowUp", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("ArrowDown", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("Enter", false), ArrowNav::Ignore);
        assert_eq!(arrow_nav_decision("a", false), ArrowNav::Ignore);
    }

    #[test]
    fn option_keys_move_highlight_and_clamp_at_both_ends() {
        assert_eq!(
            option_key_decision("ArrowDown", 3, 0, false, true),
            OptionKeyAction::MoveNext
        );
        assert_eq!(
            option_key_decision("ArrowUp", 3, 2, false, true),
            OptionKeyAction::MovePrev
        );
        // Clamp: Down on the last option and Up on the first are no-ops (no wrap).
        assert_eq!(
            option_key_decision("ArrowDown", 3, 2, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("ArrowUp", 3, 0, false, true),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn option_enter_selects_the_highlighted_option() {
        assert_eq!(
            option_key_decision("Enter", 3, 1, false, true),
            OptionKeyAction::Select
        );
    }

    #[test]
    fn option_keys_ignored_while_typing_or_on_text_questions() {
        // Editable focus → the field/caret owns Up/Down/Enter.
        assert_eq!(
            option_key_decision("ArrowDown", 3, 0, true, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", 3, 0, true, true),
            OptionKeyAction::Ignore
        );
        // Text question (not an option question) → the textarea owns the keys.
        assert_eq!(
            option_key_decision("ArrowDown", 0, 0, false, false),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", 0, 0, false, false),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn option_keys_ignore_unhandled_keys_and_empty_option_lists() {
        // Left/Right stay with the question-nav path; other keys are no-ops.
        assert_eq!(
            option_key_decision("ArrowLeft", 3, 1, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("a", 3, 1, false, true),
            OptionKeyAction::Ignore
        );
        // Zero options can't be highlighted or selected even if flagged option-y.
        assert_eq!(
            option_key_decision("Enter", 0, 0, false, true),
            OptionKeyAction::Ignore
        );
    }

    #[test]
    fn submit_gate_blocks_until_every_answer_present() {
        // Navigation is free, but any empty slot blocks the combined send.
        assert!(!all_answered(&answers(&["x", "", "z"])));
        assert!(!all_answered(&answers(&["", "y", "z"])));
        assert!(all_answered(&answers(&["x", "y", "z"])));
    }

    #[test]
    fn option_slot_count_appends_other_only_for_option_questions() {
        // Text questions have no highlightable slots; option questions gain
        // one trailing "Other" slot.
        assert_eq!(option_slot_count(0), 0);
        assert_eq!(option_slot_count(1), 2);
        assert_eq!(option_slot_count(3), 4);
    }

    #[test]
    fn is_other_answer_only_for_non_empty_off_menu_text() {
        let opts = vec!["red".to_string(), "blue".to_string()];
        assert!(!is_other_answer("", &opts));
        assert!(!is_other_answer("   ", &opts));
        assert!(!is_other_answer("red", &opts));
        // Comparison is trimmed: padded option text is not a custom answer.
        assert!(!is_other_answer(" red ", &opts));
        assert!(is_other_answer("chartreuse", &opts));
    }

    #[test]
    fn default_highlight_prefers_selection_then_other_then_first() {
        let opts = vec!["red".to_string(), "blue".to_string()];
        assert_eq!(default_highlight(&opts, "blue"), 1);
        // Trimmed match still lands on the option, not the Other slot.
        assert_eq!(default_highlight(&opts, " blue "), 1);
        // A custom answer re-seeds onto the trailing "Other" slot.
        assert_eq!(default_highlight(&opts, "chartreuse"), 2);
        assert_eq!(default_highlight(&opts, ""), 0);
    }

    #[test]
    fn other_slot_advances_only_on_keyboard_with_custom_answer() {
        // Keyboard+custom advances; keyboard without custom and mouse open/edit.
        assert!(other_slot_advances(true, true));
        assert!(!other_slot_advances(true, false));
        assert!(!other_slot_advances(false, true));
        assert!(!other_slot_advances(false, false));
    }

    #[test]
    fn option_keys_reach_and_clamp_at_the_other_slot() {
        let slots = option_slot_count(2);
        // Down reaches/clamps at "Other"; Enter opens its free-text box.
        assert_eq!(
            option_key_decision("ArrowDown", slots, 1, false, true),
            OptionKeyAction::MoveNext
        );
        assert_eq!(
            option_key_decision("ArrowDown", slots, 2, false, true),
            OptionKeyAction::Ignore
        );
        assert_eq!(
            option_key_decision("Enter", slots, 2, false, true),
            OptionKeyAction::Select
        );
    }

    #[test]
    fn free_text_box_gated_behind_other_on_option_questions() {
        // Text always shows; options require "Other" open or a saved custom answer.
        assert!(free_text_visible(0, false, false));
        assert!(!free_text_visible(3, false, false));
        assert!(free_text_visible(3, true, false));
        assert!(free_text_visible(3, false, true));
    }

    #[test]
    fn stepper_keys_gated_on_surface_visibility() {
        assert!(!stepper_keys_enabled(false, true));
        assert!(stepper_keys_enabled(true, true));
        assert!(!stepper_keys_enabled(true, false));
    }

    #[test]
    fn only_the_focused_stepper_answers_a_keypress() {
        // Focus inside one form picks it and rules out every sibling, so two
        // pending asks can't both commit a default from one Enter.
        assert!(stepper_owns_focus(false, true, 3));
        assert!(!stepper_owns_focus(false, false, 3));
    }

    #[test]
    fn body_focus_only_drives_a_lone_stepper() {
        // Focus falls to <body> whenever the focused node unmounts; a sole
        // on-screen form still takes keys, but siblings force a deliberate pick.
        assert!(stepper_owns_focus(true, false, 1));
        assert!(!stepper_owns_focus(true, false, 2));
        assert!(!stepper_owns_focus(true, false, 0));
        // The lone count is a sibling test, not a self test: an off-screen form
        // sees a count of 1 too, and its own visibility gate is what excludes it.
        assert!(!stepper_keys_enabled(
            false,
            stepper_owns_focus(true, false, 1)
        ));
    }

    #[test]
    fn a_focused_form_suppresses_defaults_even_off_screen() {
        // Parking the drawer doesn't blur: the focused option button would
        // still activate natively on Enter, walking the batch out of sight.
        assert!(suppress_default(true, true, false));
        assert!(suppress_default(true, false, true));
        assert!(!suppress_default(true, false, false));
        assert!(!suppress_default(false, true, true));
    }

    #[test]
    fn parked_surface_is_offscreen_despite_being_laid_out() {
        // The agent drawer stays mounted at translateX(100%): full size, fully
        // past the right edge; at 1040 it is on screen.
        assert!(!rect_on_screen(1440.0, 0.0, 1840.0, 900.0, 1440.0, 900.0));
        assert!(rect_on_screen(1040.0, 0.0, 1440.0, 900.0, 1440.0, 900.0));
        // Parked off the left edge, and pushed below the fold.
        assert!(!rect_on_screen(-400.0, 0.0, 0.0, 900.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 900.0, 300.0, 1200.0, 1440.0, 900.0));
        // Collapsed to nothing: display:none, zero height, zero width.
        assert!(!rect_on_screen(0.0, 0.0, 0.0, 0.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 40.0, 300.0, 40.0, 1440.0, 900.0));
        assert!(!rect_on_screen(10.0, 40.0, 10.0, 300.0, 1440.0, 900.0));
        // Scrolled fully above the fold, and partly off the top.
        assert!(!rect_on_screen(10.0, -300.0, 300.0, 0.0, 1440.0, 900.0));
        assert!(rect_on_screen(10.0, -50.0, 300.0, 40.0, 1440.0, 900.0));
    }

    #[test]
    fn enter_yields_to_a_focused_control_that_is_not_an_option_slot() {
        // Tabbing to Dismiss/ANSWER LATER/Next/a chip must activate it, not
        // commit the highlighted option.
        assert!(!stepper_owns_key("Enter", false, true, false));
        assert!(stepper_owns_key("Enter", false, true, true));
        // Text questions never take Enter — the answer box owns it.
        assert!(!stepper_owns_key("Enter", false, false, true));
        // Arrows don't care which control holds focus; Enter does.
        assert!(stepper_owns_key("ArrowLeft", false, false, false));
        assert!(stepper_owns_key("ArrowRight", false, true, false));
        // Up/Down only move a highlight that exists.
        assert!(stepper_owns_key("ArrowUp", false, true, true));
        assert!(!stepper_owns_key("ArrowDown", false, false, true));
        // Typing owns every key.
        assert!(!stepper_owns_key("Enter", true, true, true));
        assert!(!stepper_owns_key("ArrowLeft", true, false, false));
        // Unhandled keys pass through to the page.
        assert!(!stepper_owns_key("a", false, true, true));
    }

    #[test]
    fn auto_repeat_is_prevented_but_never_acts() {
        // The ordering that keeps a held Enter from walking the batch: focus
        // sits on an option button, so failing to prevent re-clicks it natively.
        let held = stepper_key_outcome("Enter", false, true, true, true, false);
        assert_eq!(
            held,
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        let tapped = stepper_key_outcome("Enter", false, true, true, false, false);
        assert_eq!(
            tapped,
            KeyOutcome {
                prevent: true,
                act: true
            }
        );
        let foreign = stepper_key_outcome("a", false, true, true, false, false);
        assert_eq!(
            foreign,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
    }

    #[test]
    fn a_claimed_keydown_never_acts_again() {
        // Pins the replay bug: the Enter that committed an "Other" answer must
        // not re-enter via the window listener and auto-pick the next default.
        let replayed = stepper_key_outcome("Enter", false, true, true, false, true);
        assert_eq!(
            replayed,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
        // Claimed arrows are equally dead — no half-owned keys.
        let arrow = stepper_key_outcome("ArrowDown", false, true, true, false, true);
        assert_eq!(
            arrow,
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
    }

    #[test]
    fn editable_is_judged_on_the_event_target_not_focus() {
        // Mid-dispatch the committing textarea unmounts and focus moves to a
        // slot button; the key still originated in the textarea.
        assert!(editable_key_origin(Some("TEXTAREA"), Some("BUTTON")));
        assert!(editable_key_origin(Some("INPUT"), None));
        // Focus in a field never editable-taints a key pressed elsewhere.
        assert!(!editable_key_origin(Some("BUTTON"), Some("TEXTAREA")));
        assert!(!editable_key_origin(Some("BODY"), Some("TEXTAREA")));
        // Element-less events (synthetic) fall back to the focused element.
        assert!(editable_key_origin(None, Some("textarea")));
        assert!(!editable_key_origin(None, Some("div")));
        assert!(!editable_key_origin(None, None));
    }

    #[test]
    fn answer_box_enter_commits_once_per_deliberate_press() {
        let act = |o: KeyOutcome| o.act;
        assert!(act(enter_outcome(false, false, false, false)));
        // Held Enter still suppresses the newline but must not commit again.
        assert_eq!(
            enter_outcome(false, true, false, false),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        // Shift keeps the newline; empty and in-flight sends suppress it.
        assert_eq!(
            enter_outcome(true, false, false, false),
            KeyOutcome {
                prevent: false,
                act: false
            }
        );
        // Empty and in-flight still swallow the newline, they just don't send.
        assert_eq!(
            enter_outcome(false, false, true, false),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
        assert_eq!(
            enter_outcome(false, false, false, true),
            KeyOutcome {
                prevent: true,
                act: false
            }
        );
    }

    #[test]
    fn clamp_highlight_pins_a_stale_slot_to_the_live_question() {
        // Highlight outlives a question switch: a 5-slot question's "Other"
        // index must not select past a 3-slot one.
        assert_eq!(clamp_highlight(4, 3), 2);
        assert_eq!(clamp_highlight(1, 3), 1);
        // No slots (text question) collapses to 0 rather than underflowing.
        assert_eq!(clamp_highlight(4, 0), 0);
    }

    #[test]
    fn focus_target_follows_the_highlight_across_slot_kinds() {
        assert_eq!(focus_target(3, 1, false), FocusTarget::Slot(1));
        // "Other" highlighted: the dashed button until its box opens.
        assert_eq!(focus_target(3, 3, false), FocusTarget::Slot(3));
        assert_eq!(focus_target(3, 3, true), FocusTarget::FreeText);
        // Box open but the highlight moved back onto a real option.
        assert_eq!(focus_target(3, 1, true), FocusTarget::Slot(1));
        assert_eq!(focus_target(0, 0, true), FocusTarget::FreeText);
        // A stale highlight clamps rather than missing every slot.
        assert_eq!(focus_target(2, 9, false), FocusTarget::Slot(2));
        assert_eq!(focus_target(0, 0, false), FocusTarget::None);
    }
}

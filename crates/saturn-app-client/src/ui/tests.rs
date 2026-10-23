use super::*;
use dioxus::prelude::*;

fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

#[test]
fn toggle_has_associated_label_and_controlled_value() {
    let html = render(|| {
        rsx! {
            ToggleField { id: "motion", label: "Reduce motion", checked: true, onchange: |_| {} }
        }
    });
    assert!(html.contains("for=\"motion\""));
    assert!(html.contains("id=\"motion\""));
    assert!(html.contains("checked"));
    assert!(html.contains("Reduce motion"));
}

#[test]
fn busy_action_is_natively_disabled_and_announces_busy() {
    let html = render(|| {
        rsx! {
            ActionButton { label: "Saving…", busy: true, onclick: |_| {} }
        }
    });
    assert!(html.contains("disabled"));
    assert!(html.contains("aria-busy=\"true\""));
    assert!(html.contains("type=\"button\""));
}

#[test]
fn editor_reports_conflict_without_dropping_the_controlled_draft() {
    let html = render(|| {
        rsx! {
            StagedTextEditor {
                id: "instructions", label: "Instructions", description: "Shared guidance",
                value: "Keep my draft", dirty: true, state: EditorState::Conflict,
                on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
            }
        }
    });
    assert!(html.contains("Keep my draft"));
    assert!(html.contains("Changed elsewhere. Draft kept."));
    assert!(html.contains("aria-describedby=\"instructions-description\""));
    assert!(html.contains("role=\"status\""));
    assert_eq!(html.matches("disabled").count(), 1);
}

#[test]
fn clean_conflict_can_reset_to_the_new_baseline_but_cannot_apply() {
    let html = render(|| {
        rsx! {
            StagedTextEditor {
                id: "instructions", label: "Instructions", description: "Shared guidance",
                value: "Saved", dirty: false, state: EditorState::Conflict,
                on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
            }
        }
    });
    assert_eq!(html.matches("disabled").count(), 1);
}

#[test]
fn clean_ready_editor_has_no_enabled_mutations() {
    let html = render(|| {
        rsx! {
            StagedTextEditor {
                id: "instructions", label: "Instructions", description: "Shared guidance",
                value: "Saved", dirty: false, state: EditorState::Ready,
                on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
            }
        }
    });
    assert_eq!(html.matches("disabled").count(), 2);
}

#[test]
fn readonly_conflict_does_not_enable_reset() {
    let html = render(|| {
        rsx! {
            StagedTextEditor {
                id: "instructions", label: "Instructions", description: "Shared guidance",
                value: "Saved", dirty: false, state: EditorState::Conflict, readonly: true,
                on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
            }
        }
    });
    assert_eq!(html.matches("disabled").count(), 2);
}

#[test]
fn readonly_editor_never_offers_enabled_mutations() {
    let html = render(|| {
        rsx! {
            StagedTextEditor {
                id: "instructions", label: "Instructions", description: "Shared guidance",
                value: "Saved", dirty: true, state: EditorState::Ready, readonly: true,
                on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
            }
        }
    });
    assert!(html.contains("readonly"));
    assert_eq!(html.matches("disabled").count(), 2);
}

#[test]
fn dialog_is_named_and_close_button_has_an_accessible_name() {
    let html = render(|| {
        rsx! {
            DialogFrame { id: "settings", title: "Settings", on_close: |_| {}, "Content" }
        }
    });
    assert!(html.contains("<dialog"));
    assert!(html.contains("aria-labelledby=\"settings-title\""));
    assert!(html.contains("id=\"settings-title\""));
    assert!(html.contains("aria-label=\"Close Settings\""));
}

#[test]
fn dialog_accepts_an_explicit_layout_variant_without_changing_its_semantics() {
    let html = render(|| {
        rsx! {
            DialogFrame {
                id: "settings", title: "Settings", class: "ui-settings-dialog",
                on_close: |_| {}, "Content"
            }
        }
    });
    assert!(html.contains("saturn-ui ui-dialog ui-settings-dialog"));
    assert!(html.contains("aria-labelledby=\"settings-title\""));
}

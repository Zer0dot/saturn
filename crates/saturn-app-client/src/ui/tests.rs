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

#[component]
fn Editor(value: String, dirty: bool, state: EditorState, readonly: bool) -> Element {
    rsx! {
        StagedTextEditor {
            id: "instructions", label: "Instructions", description: "Shared guidance",
            value, dirty, state, readonly,
            on_input: |_| {}, on_apply: |_| {}, on_reset: |_| {},
        }
    }
}

#[test]
fn editor_enables_only_the_mutations_its_state_allows() {
    let conflict_kept: &[&str] = &[
        "Keep my draft",
        "Changed elsewhere. Draft kept.",
        "aria-describedby=\"instructions-description\"",
        "role=\"status\"",
    ];
    for (value, dirty, state, readonly, disabled, present) in [
        (
            "Keep my draft",
            true,
            EditorState::Conflict,
            false,
            1,
            conflict_kept,
        ),
        // A clean conflict can reset to the new baseline but cannot apply.
        ("Saved", false, EditorState::Conflict, false, 1, &[]),
        ("Saved", false, EditorState::Ready, false, 2, &[]),
        ("Saved", false, EditorState::Conflict, true, 2, &[]),
        ("Saved", true, EditorState::Ready, true, 2, &["readonly"]),
    ] {
        let props = EditorProps {
            value: value.into(),
            dirty,
            state,
            readonly,
        };
        let mut dom = VirtualDom::new_with_props(Editor, props);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert_eq!(html.matches("disabled").count(), disabled, "{html}");
        for needle in present {
            assert!(html.contains(needle), "{needle}: {html}");
        }
    }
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

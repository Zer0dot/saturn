//! Step 2 body: a prefilled, editable prompt with click-to-fill alternative
//! chips and a spawn button. Clicking a chip *fills* the textarea (the user can
//! still edit it); "Spawn →" commits. `on_spawn` receives the final prompt.

use dioxus::prelude::*;

#[component]
pub fn GoalPicker(prompt: String, chips: Vec<String>, on_spawn: Callback<String>) -> Element {
    let mut text = use_signal(|| prompt.clone());
    let empty = text.read().trim().is_empty();

    rsx! {
        div {
            // 400px fits the card's content box (max-w-440 − p-5×2); min() keeps
            // it from overflowing the card on narrow viewports.
            class: "flex flex-col gap-3",
            style: "width: min(400px, 80vw);",
            div {
                h3 {
                    class: "font-mono text-[11px] text-gold font-bold mb-1",
                    style: "letter-spacing: 0.18em;",
                    "PICK A GOAL"
                }
                p {
                    class: "text-cream/70 text-xs",
                    "Give your agent something interesting. It'll build a team to handle it."
                }
            }
            textarea {
                class: "w-full h-24 p-2 text-sm text-cream resize-none focus:outline-none",
                style: "background-color: rgba(0,0,0,0.3); border: 1px solid var(--border); border-radius: 2px;",
                value: "{text}",
                oninput: move |e| text.set(e.value()),
            }
            // Alternatives — click fills the textarea; user confirms with Spawn.
            div {
                class: "flex flex-col gap-1.5",
                for chip in chips.iter() {
                    ChipButton { key: "{chip}", target: text, chip: chip.clone() }
                }
            }
            div {
                class: "flex justify-end",
                button {
                    r#type: "button",
                    class: "px-3 py-1.5 rounded-sm text-xs font-mono bg-gold text-bg hover:bg-amber font-medium disabled:opacity-40 disabled:pointer-events-none",
                    disabled: empty,
                    onclick: move |_| on_spawn.call(text.read().clone()),
                    "Spawn \u{2192}"
                }
            }
        }
    }
}

#[component]
fn ChipButton(target: Signal<String>, chip: String) -> Element {
    let mut target = target;
    // Selected = this chip's text is what's currently in the textarea. Reading
    // `target` subscribes us, so editing the field away from a chip clears its
    // highlight — the feedback never lies about what's actually staged.
    let selected = *target.read() == chip;
    let (text_cls, border, bg) = if selected {
        ("text-cream", "var(--border-hot)", "rgba(212,168,87,0.10)")
    } else {
        ("text-cream/80", "var(--border)", "transparent")
    };
    let glyph = if selected { "\u{2713}" } else { "\u{2295}" }; // ✓ when staged, ⊕ otherwise
    rsx! {
        button {
            r#type: "button",
            class: "text-left text-xs {text_cls} hover:text-cream px-2 py-1.5 transition-colors",
            style: "border: 1px solid {border}; border-radius: 2px; background-color: {bg};",
            onclick: move |_| target.set(chip.clone()),
            "{glyph} {chip}"
        }
    }
}

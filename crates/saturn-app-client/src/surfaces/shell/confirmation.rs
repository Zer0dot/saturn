use super::confirmation_state::{Activation, Confirmation};
use crate::ui::ButtonTone;
use dioxus::prelude::*;

/// The same button becomes Confirm, with a short deliberate-click delay. Its
/// identity must include the target/operation (and session where available).
#[component]
pub fn DelayedConfirmButton(
    identity: String,
    label: String,
    on_confirm: EventHandler<()>,
    #[props(default)] disabled: bool,
    #[props(default)] menu: bool,
    #[props(default)] description: String,
    /// Tone of the non-menu button; Danger unless the action is not destructive.
    #[props(default = ButtonTone::Danger)]
    tone: ButtonTone,
    /// Accessible name when the visible label is shortened.
    #[props(default)]
    aria_label: Option<String>,
) -> Element {
    let danger = menu || tone == ButtonTone::Danger;
    let class = if menu {
        "ui-shell-menu-action ui-inline-confirm".to_owned()
    } else {
        format!("{} ui-inline-confirm", tone.class())
    };
    let name = aria_label.unwrap_or_else(|| label.clone());
    let mut state = use_signal(Confirmation::default);
    let armed = state.read().armed(&identity);
    let ready = state.read().ready(&identity);
    let activation_identity = identity.clone();
    rsx! {
        button {
            class,
            r#type: "button", disabled, role: if menu { "menuitem" } else { "button" },
            title: description,
            "data-danger": danger.to_string(), "data-confirm-armed": armed.to_string(), "data-confirm-ready": ready.to_string(),
            aria_disabled: (disabled || armed && !ready).to_string(),
            aria_label: if armed { "Confirm".to_owned() } else { name },
            onblur: move |_| state.write().cancel(),
            onkeydown: move |event: KeyboardEvent| {
                if event.key() == Key::Escape && state.peek().armed(&identity) {
                    event.prevent_default(); event.stop_propagation(); state.write().cancel();
                } else if event.is_auto_repeating() && (event.key() == Key::Enter || event.key() == Key::Character(" ".into())) {
                    event.prevent_default();
                }
            },
            onclick: move |_| {
                let action = state.write().activate(&activation_identity, disabled);
                match action {
                    Activation::Ignore => {},
                    Activation::Confirm => on_confirm.call(()),
                    Activation::Arm(serial) => {
                        let identity = activation_identity.clone();
                        spawn(async move {
                            gloo_timers::future::TimeoutFuture::new(1000).await;
                            if let Ok(mut current) = state.try_write() { current.elapsed(&identity, serial); }
                        });
                    }
                }
            },
            if menu { span { class: "ui-shell-menu-icon", "aria-hidden": "true", "×" } }
            span { class: "ui-inline-confirm-label", "aria-hidden": "true",
                span { style: if armed { "opacity:0" } else { "opacity:1" }, "{label}" }
                span { style: if armed { "opacity:1" } else { "opacity:0" }, "Confirm" }
            }
        }
    }
}

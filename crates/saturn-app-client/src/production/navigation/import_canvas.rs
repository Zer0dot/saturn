//! Import a backup into a separate canvas; the caller owns readiness/navigation.
use crate::{models::CurrentUserState, net::api};
use dioxus::prelude::*;
use saturn_app_client::ui::DialogFrame;
use wasm_bindgen::JsCast;

const FILE_INPUT: &str = "production-new-canvas-archive";

#[derive(Clone, Default)]
struct Attempt {
    key: Option<String>,
    pending: bool,
    completed: bool,
    error: Option<api::ImportNewCanvasError>,
}

impl Attempt {
    fn changed(&mut self) {
        if !self.pending {
            *self = Self::default();
        }
    }

    fn start(
        &mut self,
        make_key: impl FnOnce() -> Result<String, api::ImportNewCanvasError>,
    ) -> Option<String> {
        if self.pending || self.completed {
            return None;
        }
        if self.key.is_none() {
            match make_key() {
                Ok(key) => self.key = Some(key),
                Err(error) => {
                    self.error = Some(error);
                    return None;
                }
            }
        }
        self.pending = true;
        self.error = None;
        self.key.clone()
    }

    fn settle(&mut self, error: Option<api::ImportNewCanvasError>) {
        self.pending = false;
        self.completed = error.is_none();
        self.error = error;
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.trim().chars().count())
}

fn selected_file() -> Option<web_sys::File> {
    web_sys::window()?
        .document()?
        .get_element_by_id(FILE_INPUT)?
        .dyn_into::<web_sys::HtmlInputElement>()
        .ok()?
        .files()?
        .item(0)
}

#[component]
pub(super) fn ImportCanvas(
    on_created: EventHandler<api::Canvas>,
    on_cancel: EventHandler<()>,
) -> Element {
    let user = use_context::<Signal<CurrentUserState>>();
    let mut name = use_signal(String::new);
    let mut file = use_signal(|| None::<web_sys::File>);
    let mut attempt = use_signal(Attempt::default);
    let submit = move |event: FormEvent| {
        event.prevent_default();
        let name = name.peek().trim().to_owned();
        if !valid_name(&name) {
            return;
        }
        let Some(file) = file.peek().clone() else {
            return;
        };
        let Some(owner) = user.peek().user.as_ref().map(|user| user.id.clone()) else {
            return;
        };
        let key = attempt.write().start(api::new_canvas_import_key);
        let Some(key) = key else {
            return;
        };
        spawn(async move {
            let result = api::import_as_new_canvas(&name, &file, &key).await;
            if user
                .peek()
                .user
                .as_ref()
                .is_none_or(|user| user.id != owner)
            {
                return;
            }
            match result {
                Ok(canvas) => {
                    attempt.write().settle(None);
                    on_created.call(canvas);
                }
                Err(error) => attempt.write().settle(Some(error)),
            }
        });
    };
    let close = move || {
        if !attempt.peek().pending {
            on_cancel.call(());
        }
    };
    let state = attempt();
    let busy = state.pending || state.completed;
    let disabled = busy || !valid_name(&name()) || file.read().is_none();
    rsx! {
        DialogFrame { id: "production-new-canvas-import", title: "Import as new canvas",
            on_close: move |_| close(),
            form { aria_label: "Import as new canvas", aria_busy: state.pending.to_string(), onsubmit: submit,
                div { class: "ui-dialog-body",
                    p { "Create a separate private canvas without changing this one. Imports agents, history, and positions; jobs stay stopped. Access and integrations aren't carried over." }
                    label { r#for: "production-new-canvas-name", "Canvas name" }
                    input { id: "production-new-canvas-name", r#type: "text", name: "name",
                        class: "ui-shell-canvas-input", autocomplete: "off", maxlength: "64",
                        value: name(), disabled: busy,
                        oninput: move |event: FormEvent| {
                            let value = event.value();
                            if !attempt.peek().pending && *name.peek() != value {
                                name.set(value);
                                attempt.write().changed();
                            }
                        },
                    }
                    label { r#for: FILE_INPUT, "Canvas archive" }
                    input { id: FILE_INPUT, r#type: "file", name: "file", disabled: busy,
                        accept: ".tar.gz,.tgz,.gz,application/gzip,application/x-gzip",
                        onchange: move |_| {
                            let value = selected_file();
                            if !attempt.peek().pending && *file.peek() != value {
                                file.set(value);
                                attempt.write().changed();
                            }
                        },
                    }
                    if let Some(error) = state.error {
                        p { role: "alert", "{error.message()}" }
                    }
                    if state.pending { p { role: "status", "Importing canvas…" } }
                }
                div { class: "ui-dialog-actions",
                    button { class: "ui-button", r#type: "button", disabled: busy, onclick: move |_| close(), "Cancel" }
                    button { class: "ui-button", r#type: "submit", disabled, "Import as new" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_retries_reuse_the_key_until_an_input_changes() {
        let mut state = Attempt::default();
        assert_eq!(state.start(|| Ok("first".into())).as_deref(), Some("first"));
        assert!(state
            .start(|| panic!("pending request must not generate another key"))
            .is_none());
        state.changed();
        assert!(state.pending);
        state.settle(Some(api::ImportNewCanvasError::Unconfirmed));
        assert_eq!(
            state
                .start(|| panic!("exact retry must reuse the key"))
                .as_deref(),
            Some("first")
        );
        state.settle(Some(api::ImportNewCanvasError::Busy));
        state.changed();
        assert_eq!(
            state.start(|| Ok("second".into())).as_deref(),
            Some("second")
        );
        state.settle(None);
        assert!(state
            .start(|| panic!("completed request must not send again"))
            .is_none());
    }

    #[test]
    fn import_name_is_trimmed_and_unicode_bounded() {
        assert!(!valid_name("  "));
        assert!(valid_name(&format!(" {} ", "é".repeat(64))));
        assert!(!valid_name(&"é".repeat(65)));
    }
}

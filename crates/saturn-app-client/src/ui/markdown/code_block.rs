use dioxus::prelude::*;
use wasm_bindgen::JsCast;

#[derive(Clone, Copy, Default, PartialEq)]
enum CopyState {
    #[default]
    Ready,
    Copying,
    Copied,
    Failed,
}

#[derive(Default)]
struct CopyFeedback {
    source: String,
    state: CopyState,
}

impl CopyFeedback {
    fn state_for(&self, code: &str) -> CopyState {
        if self.source == code {
            self.state
        } else {
            CopyState::Ready
        }
    }

    fn finish(&mut self, code: &str, succeeded: bool) {
        if self.source == code && self.state == CopyState::Copying {
            self.state = if succeeded {
                CopyState::Copied
            } else {
                CopyState::Failed
            };
        }
    }
}

fn write_clipboard(code: &str) -> Result<js_sys::Promise, wasm_bindgen::JsValue> {
    let window = web_sys::window().ok_or(wasm_bindgen::JsValue::NULL)?;
    // Clipboard is absent on insecure origins and in some browsers.
    let clipboard = js_sys::Reflect::get(window.navigator().as_ref(), &"clipboard".into())?
        .dyn_into::<web_sys::Clipboard>()?;
    Ok(clipboard.write_text(code))
}

#[component]
pub(super) fn CodeBlock(lang: Option<String>, code: ReadSignal<String>) -> Element {
    let mut feedback = use_signal(CopyFeedback::default);
    let state = feedback.read().state_for(&code.read());
    let label = match state {
        CopyState::Ready => "Copy code",
        CopyState::Copying => "Copying…",
        CopyState::Copied => "Copied",
        CopyState::Failed => "Copy failed — retry",
    };
    let color = match state {
        CopyState::Copied => "text-good",
        CopyState::Failed => "text-rose-400",
        _ => "text-gray-500",
    };

    rsx! {
        div { class: "mb-2 rounded bg-gray-950 border border-gray-700 overflow-hidden",
            div { class: "flex items-center justify-between px-2 py-0.5 text-[10px] border-b border-gray-700",
                span { class: "text-gray-500 font-mono", "{lang.as_deref().unwrap_or_default()}" }
                button {
                    r#type: "button",
                    class: "flex items-center gap-1 p-1 rounded hover:text-gray-200 focus-visible:outline focus-visible:outline-1 {color}",
                    title: "{label}",
                    aria_label: "Copy code",
                    disabled: state == CopyState::Copying,
                    onmousedown: move |event| event.stop_propagation(),
                    onclick: move |event| {
                        event.stop_propagation();
                        let text = code();
                        feedback.set(CopyFeedback { source: text.clone(), state: CopyState::Copying });
                        // Start the write in the click handler to retain user activation.
                        match write_clipboard(&text) {
                            Ok(promise) => {
                                spawn(async move {
                                    let succeeded = wasm_bindgen_futures::JsFuture::from(promise).await.is_ok();
                                    if let Ok(mut feedback) = feedback.try_write() {
                                        feedback.finish(&text, succeeded);
                                    }
                                });
                            }
                            Err(_) => feedback.write().finish(&text, false),
                        }
                    },
                    svg {
                        class: "w-3 h-3",
                        "aria-hidden": "true",
                        view_box: "0 0 24 24",
                        fill: "none",
                        stroke: "currentColor",
                        stroke_width: "2",
                        stroke_linecap: "round",
                        stroke_linejoin: "round",
                        if state == CopyState::Copied {
                            polyline { points: "20 6 9 17 4 12" }
                        } else {
                            rect { x: "9", y: "9", width: "13", height: "13", rx: "2", ry: "2" }
                            path { d: "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" }
                        }
                    }
                    span { role: "status", aria_live: "polite",
                        if state != CopyState::Ready { "{label}" }
                    }
                }
            }
            pre { class: "p-2 text-xs font-mono text-gray-300 overflow-x-auto whitespace-pre-wrap",
                code { "{code}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_reports_success_failure_and_allows_retry() {
        let mut feedback = CopyFeedback {
            source: "one\ntwo\n".into(),
            state: CopyState::Copying,
        };
        feedback.finish("one\ntwo\n", false);
        assert!(feedback.state_for("one\ntwo\n") == CopyState::Failed);
        feedback.state = CopyState::Copying;
        feedback.finish("one\ntwo\n", true);
        assert!(feedback.state_for("one\ntwo\n") == CopyState::Copied);
    }

    #[test]
    fn streaming_changes_hide_stale_feedback_and_ignore_old_completion() {
        let mut feedback = CopyFeedback {
            source: "old".into(),
            state: CopyState::Copying,
        };
        assert!(feedback.state_for("new") == CopyState::Ready);
        feedback.source = "new".into();
        feedback.finish("old", true);
        assert!(feedback.state_for("new") == CopyState::Copying);
        feedback.finish("new", false);
        assert!(feedback.state_for("new") == CopyState::Failed);
        assert!(feedback.state_for("next chunk") == CopyState::Ready);
    }
}

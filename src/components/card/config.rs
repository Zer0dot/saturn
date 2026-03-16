use dioxus::prelude::*;

use crate::models::GraphState;

#[component]
pub fn ConfigView(agent_id: String) -> Element {
    let mut graph = use_context::<Signal<GraphState>>();

    let graph_r = graph.read();
    let node = graph_r.nodes.get(&agent_id);
    let (title, addendum) = match node {
        Some(n) => (n.title.clone(), n.prompt_addendum.clone().unwrap_or_default()),
        None => return rsx! {},
    };
    drop(graph_r);

    let agent_for_title = agent_id.clone();
    let agent_for_addendum = agent_id.clone();
    let agent_for_save = agent_id.clone();

    rsx! {
        div {
            class: "h-full overflow-y-auto p-4 flex flex-col gap-4",

            // Name
            div {
                class: "flex flex-col gap-1.5",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Name"
                }
                input {
                    class: "w-full px-3 py-2 bg-gray-800 border border-gray-600 rounded-md \
                            text-sm text-gray-200 placeholder-gray-500 \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    r#type: "text",
                    value: "{title}",
                    oninput: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_title) {
                            node.title = evt.value();
                        }
                    },
                }
            }

            // Prompt addendum
            div {
                class: "flex flex-col gap-1.5 flex-1",
                label {
                    class: "text-xs font-medium text-gray-400 uppercase tracking-wider",
                    "Prompt addendum"
                }
                p {
                    class: "text-xs text-gray-500",
                    "Appended to the base AMS system prompt"
                }
                textarea {
                    class: "w-full flex-1 min-h-[100px] px-3 py-2 bg-gray-800 border border-gray-600 \
                            rounded-md text-sm text-gray-200 placeholder-gray-500 resize-none \
                            focus:outline-none focus:border-blue-500 focus:ring-1 focus:ring-blue-500",
                    placeholder: "Personality, role, constraints...",
                    value: "{addendum}",
                    oninput: move |evt| {
                        if let Some(node) = graph.write().nodes.get_mut(&agent_for_addendum) {
                            let val = evt.value();
                            node.prompt_addendum = if val.is_empty() { None } else { Some(val) };
                        }
                    },
                }
            }

            // Actions
            div {
                class: "flex justify-end pt-2",
                button {
                    class: "px-4 py-1.5 bg-blue-600 hover:bg-blue-500 text-white text-sm \
                            font-medium rounded-md transition-colors",
                    onclick: move |_| {
                        let g = graph.read();
                        let (title, addendum) = match g.nodes.get(&agent_for_save) {
                            Some(n) => (n.title.clone(), n.prompt_addendum.clone()),
                            None => return,
                        };
                        drop(g);

                        wasm_bindgen_futures::spawn_local(async move {
                            if let Err(e) = crate::net::api::create_node(&title, "agent").await {
                                web_sys::console::warn_1(
                                    &format!("[create_node] {e}").into(),
                                );
                            }
                        });

                        // Suppress unused variable warning — addendum will be sent
                        // with the API call once the endpoint accepts it
                        let _ = addendum;
                    },
                    "Save"
                }
            }
        }
    }
}

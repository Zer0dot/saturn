//! Canvases beside the wordmark: the current canvas's name opens a menu of
//! real links to each canvas's home and an action to create another; without
//! a canvas registry, or off the listed canvases, nothing.

use crate::models::CurrentUserState;
use crate::net::api::{self, Canvas, CreateCanvasError};
use dioxus::prelude::*;
use saturn_app_client::canvas;

const MAX_NAME_CHARS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Link {
    name: String,
    href: String,
    current: bool,
}

/// A canvas's home, keeping this page's query (the production opt-in).
fn home_href(path: &str, search: &str) -> String {
    format!("{path}/{search}")
}

fn links(canvases: &[Canvas], search: &str) -> Vec<Link> {
    canvases
        .iter()
        .map(|c| Link {
            name: c.name.clone(),
            href: home_href(&c.path, search),
            current: c.path == canvas::prefix(),
        })
        .collect()
}

fn current(canvases: &[Canvas]) -> Option<&Canvas> {
    canvases.iter().find(|c| c.path == canvas::prefix())
}

/// Tab title on a non-default canvas, so tabs of different canvases differ.
fn title(canvases: &[Canvas]) -> Option<String> {
    if canvas::is_default() {
        return None;
    }
    current(canvases).map(|c| format!("{} · Saturn", c.name))
}

fn submitted(draft: &str) -> Option<String> {
    let name = draft.trim();
    (1..=MAX_NAME_CHARS)
        .contains(&name.chars().count())
        .then(|| name.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Limit,
    Create,
    Start,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::Limit => "Canvas limit reached",
            Self::Create => "Couldn't create canvas",
            Self::Start => "Canvas didn't start",
        }
    }
}

impl From<CreateCanvasError> for Failure {
    fn from(error: CreateCanvasError) -> Self {
        match error {
            CreateCanvasError::Limit => Self::Limit,
            CreateCanvasError::Failed => Self::Create,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Menu {
    Closed,
    Open {
        failure: Option<Failure>,
    },
    Naming {
        draft: String,
        failure: Option<Failure>,
    },
    /// Creating, then waiting for the new canvas to answer. Closing the menu
    /// keeps the canvas but drops the navigation (`ticket` no longer matches).
    Pending {
        name: String,
        ticket: u64,
    },
}

impl Menu {
    fn failure(&self) -> Option<Failure> {
        match self {
            Self::Open { failure } | Self::Naming { failure, .. } => *failure,
            _ => None,
        }
    }

    fn pending(&self, ticket: u64) -> bool {
        matches!(self, Self::Pending { ticket: t, .. } if *t == ticket)
    }
}

pub(super) struct CanvasSwitcher {
    pub head: Option<Element>,
    pub title: Option<String>,
}

fn current_search() -> String {
    web_sys::window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default()
}

fn navigate(href: &str) {
    if let Some(window) = web_sys::window() {
        let _ = window.location().assign(href);
    }
}

pub(super) fn use_canvases(collapsed: bool) -> CanvasSwitcher {
    let user = use_context::<Signal<CurrentUserState>>();
    let mut listed = use_resource(move || {
        let signed_in = user.read().user.is_some();
        async move {
            if !signed_in {
                return Vec::new();
            }
            api::list_canvases().await.unwrap_or_default()
        }
    });
    let mut menu = use_signal(|| Menu::Closed);
    let mut tickets = use_signal(|| 0_u64);
    let search = use_hook(current_search);
    let create_search = search.clone();
    let create = use_callback(move |name: String| {
        let ticket = *tickets.peek() + 1;
        tickets.set(ticket);
        menu.set(Menu::Pending {
            name: name.clone(),
            ticket,
        });
        let search = create_search.clone();
        spawn(async move {
            let canvas = match api::create_canvas(&name).await {
                Ok(canvas) => canvas,
                Err(error) => {
                    if menu.peek().pending(ticket) {
                        menu.set(Menu::Naming {
                            draft: name,
                            failure: Some(error.into()),
                        });
                    }
                    return;
                }
            };
            let ready = api::wait_until_ready(&canvas.path).await;
            if ready && menu.peek().pending(ticket) {
                navigate(&home_href(&canvas.path, &search));
                return;
            }
            listed.restart();
            if menu.peek().pending(ticket) {
                menu.set(Menu::Open {
                    failure: Some(Failure::Start),
                });
            }
        });
    });

    let canvases = listed.read().clone().unwrap_or_default();
    let title = title(&canvases);
    let Some(current_name) = current(&canvases).map(|c| c.name.clone()) else {
        return CanvasSwitcher { head: None, title };
    };
    let state = menu();
    let open = state != Menu::Closed;
    let failure = state.failure();
    let links = links(&canvases, &search);
    let toggle = move |_| {
        let next = if *menu.peek() == Menu::Closed {
            Menu::Open { failure: None }
        } else {
            Menu::Closed
        };
        menu.set(next);
    };
    let head = rsx! {
        button { class: "ui-shell-canvas-switch ui-shell-label", r#type: "button",
            tabindex: if collapsed { "-1" } else { "0" },
            aria_haspopup: "true", aria_expanded: open.to_string(),
            title: current_name.clone(), onclick: toggle,
            span { class: "ui-shell-canvas-name", "{current_name}" }
            span { class: "ui-shell-disclosure", aria_hidden: "true", "⌄" }
        }
        if open {
            div { class: "ui-shell-menu-dismiss ui-shell-canvas-dismiss", aria_hidden: "true",
                onpointerdown: move |_| menu.set(Menu::Closed),
            }
            div { class: "ui-shell-agent-menu ui-shell-canvas-menu", role: "group", aria_label: "Canvases",
                onkeydown: move |event: KeyboardEvent| {
                    if event.key() == Key::Escape {
                        event.prevent_default();
                        event.stop_propagation();
                        menu.set(Menu::Closed);
                    }
                },
                for link in links {
                    a { key: "{link.href}", class: "ui-shell-menu-action", href: link.href.clone(),
                        aria_current: if link.current { "page" },
                        onclick: move |event: MouseEvent| {
                            // A plain click on this canvas only closes the menu;
                            // modified clicks keep their native new-tab meaning.
                            if link.current && event.modifiers().is_empty() {
                                event.prevent_default();
                            }
                            if event.modifiers().is_empty() {
                                menu.set(Menu::Closed);
                            }
                        },
                        span { class: "ui-shell-menu-icon", aria_hidden: "true", if link.current { "✓" } }
                        span { class: "ui-shell-canvas-name", "{link.name}" }
                    }
                }
                div { class: "ui-shell-menu-separator", role: "separator" }
                {match state {
                    Menu::Naming { draft, .. } => rsx! {
                        form { class: "ui-shell-canvas-form",
                            onsubmit: move |event: FormEvent| {
                                event.prevent_default();
                                let draft = match &*menu.peek() {
                                    Menu::Naming { draft, .. } => draft.clone(),
                                    _ => return,
                                };
                                if let Some(name) = submitted(&draft) {
                                    create.call(name);
                                }
                            },
                            input { class: "ui-shell-canvas-input", r#type: "text", name: "canvas-name",
                                placeholder: "Canvas name", maxlength: "{MAX_NAME_CHARS}",
                                autocomplete: "off", spellcheck: "false", aria_label: "Canvas name",
                                value: draft,
                                onmounted: move |event: MountedEvent| async move {
                                    let _ = event.set_focus(true).await;
                                },
                                oninput: move |event: FormEvent| {
                                    menu.set(Menu::Naming { draft: event.value(), failure: None });
                                },
                            }
                        }
                    },
                    Menu::Pending { name, .. } => rsx! {
                        div { class: "ui-shell-menu-action ui-shell-canvas-pending", aria_busy: "true",
                            span { class: "ui-shell-menu-icon ui-shell-status-working", aria_hidden: "true",
                                span { class: "ui-shell-status-dot" }
                            }
                            span { class: "ui-shell-canvas-name", "{name}" }
                        }
                    },
                    _ => rsx! {
                        button { class: "ui-shell-menu-action", r#type: "button",
                            onclick: move |_| menu.set(Menu::Naming { draft: String::new(), failure: None }),
                            span { class: "ui-shell-menu-icon", aria_hidden: "true", "+" }
                            "New canvas"
                        }
                    },
                }}
                if let Some(failure) = failure {
                    div { class: "ui-shell-menu-error", role: "alert", "{failure.message()}" }
                }
            }
        }
    };
    CanvasSwitcher {
        head: Some(head),
        title,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(paths: &[(&str, &str)]) -> Vec<Canvas> {
        paths
            .iter()
            .map(|(name, path)| Canvas {
                id: path.rsplit('/').next().unwrap_or("default").to_owned(),
                name: (*name).to_owned(),
                path: (*path).to_owned(),
            })
            .collect()
    }

    #[test]
    fn the_switcher_names_any_listed_current_canvas_and_nothing_else() {
        // No registry (or no answer): nothing.
        assert_eq!(current(&[]), None);
        // One canvas: its name, and a menu of just that canvas, current.
        let single = listed(&[("Default", "")]);
        assert_eq!(current(&single).map(|c| c.name.as_str()), Some("Default"));
        assert_eq!(
            links(&single, "?ui-production=1"),
            [Link {
                name: "Default".into(),
                href: "/?ui-production=1".into(),
                current: true
            }]
        );
        let both = listed(&[("Default", ""), ("Research", "/c/r1")]);
        canvas::with_prefix("/c/r1", || {
            assert_eq!(current(&both).map(|c| c.name.as_str()), Some("Research"));
            // A canvas missing from the list has no name to show.
            assert_eq!(current(&single), None);
        });
    }

    #[test]
    fn links_lead_to_each_canvas_home_keeping_the_query() {
        let canvases = listed(&[("Default", ""), ("Research", "/c/r1")]);
        let on_default = links(&canvases, "?ui-production=1");
        assert_eq!(on_default[0].href, "/?ui-production=1");
        assert_eq!(on_default[1].href, "/c/r1/?ui-production=1");
        assert_eq!(
            on_default.iter().map(|l| l.current).collect::<Vec<_>>(),
            [true, false]
        );
        canvas::with_prefix("/c/r1", || {
            let on_research = links(&canvases, "");
            assert_eq!(on_research[0].href, "/");
            assert_eq!(on_research[1].href, "/c/r1/");
            assert_eq!(
                on_research.iter().map(|l| l.current).collect::<Vec<_>>(),
                [false, true]
            );
        });
    }

    #[test]
    fn only_a_non_default_canvas_names_itself_in_the_tab_title() {
        let canvases = listed(&[("Default", ""), ("Research", "/c/r1")]);
        assert_eq!(title(&canvases), None);
        canvas::with_prefix("/c/r1", || {
            assert_eq!(title(&canvases).as_deref(), Some("Research · Saturn"));
            assert_eq!(title(&[]), None);
        });
        canvas::with_prefix("/c/unlisted", || assert_eq!(title(&canvases), None));
    }

    #[test]
    fn a_new_canvas_name_is_trimmed_and_bounded() {
        assert_eq!(submitted("  Research  ").as_deref(), Some("Research"));
        assert_eq!(submitted("   "), None);
        assert_eq!(
            submitted(&"é".repeat(64)).map(|n| n.chars().count()),
            Some(64)
        );
        assert_eq!(submitted(&"é".repeat(65)), None);
    }

    #[test]
    fn closing_the_menu_drops_a_pending_navigation() {
        let pending = Menu::Pending {
            name: "Research".into(),
            ticket: 2,
        };
        assert!(pending.pending(2));
        assert!(!pending.pending(1));
        assert!(!Menu::Closed.pending(2));
        assert_eq!(pending.failure(), None);
        assert_eq!(
            Menu::Open {
                failure: Some(Failure::from(CreateCanvasError::Limit))
            }
            .failure(),
            Some(Failure::Limit)
        );
    }
}

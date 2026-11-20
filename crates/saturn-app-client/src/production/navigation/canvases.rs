//! Canvases beside the wordmark: the current canvas's name opens a menu of
//! real links to each canvas's home and actions to create or rename canvases.

use super::import_canvas::ImportCanvas;
use crate::models::CurrentUserState;
use crate::net::api::{self, Canvas, CreateCanvasError, DeleteCanvasError, RenameCanvasError};
use dioxus::prelude::*;
use saturn_app_client::{canvas, ui::DialogFrame};
use wasm_bindgen::JsCast;

const MAX_NAME_CHARS: usize = 64;
const SWITCH_ID: &str = "production-canvas-switch";
const RENAME_ERROR_ID: &str = "production-canvas-rename-error";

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

fn can_import_as_new(canvases: &[Canvas]) -> bool {
    current(canvases).is_some_and(|canvas| canvas.can_import_as_new)
}

fn rename_target(canvases: &[Canvas]) -> Option<&Canvas> {
    current(canvases).filter(|canvas| canvas.can_rename)
}

fn delete_target(canvases: &[Canvas]) -> Option<&Canvas> {
    current(canvases).filter(|canvas| {
        canvas.can_delete
            && !canvas::is_default()
            && canvas.id != "default"
            && !canvas.path.is_empty()
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Deletion {
    target: Canvas,
    user_id: String,
    pending: bool,
    error: Option<DeleteCanvasError>,
}

impl Deletion {
    fn begin(&mut self, user_id: Option<&str>, canvases: &[Canvas]) -> bool {
        if self.pending
            || self.error == Some(DeleteCanvasError::AlreadyRetired)
            || user_id != Some(self.user_id.as_str())
            || delete_target(canvases)
                .is_none_or(|row| row.id != self.target.id || row.path != self.target.path)
        {
            return false;
        }
        self.pending = true;
        self.error = None;
        true
    }
}

fn title(canvases: &[Canvas]) -> Option<String> {
    current(canvases).map(|canvas| {
        if canvas::is_default() && canvas.name == "Default" {
            "Saturn".into()
        } else {
            format!("{} · Saturn", canvas.name)
        }
    })
}

#[derive(Clone)]
struct RenamedCanvas {
    // A GET started before this save may still finish with the old name.
    revision: u64,
    user_id: String,
    canvas: Canvas,
}

impl RenamedCanvas {
    fn apply(&self, canvases: &mut [Canvas], user_id: &str, seen_revision: u64) {
        if self.user_id != user_id || self.revision <= seen_revision {
            return;
        }
        if let Some(row) = canvases
            .iter_mut()
            .find(|row| row.id == self.canvas.id && row.path == self.canvas.path)
        {
            row.name.clone_from(&self.canvas.name);
        }
    }
}

fn rename_error(error: RenameCanvasError) -> &'static str {
    match error {
        RenameCanvasError::InvalidName => "Enter a name of 1–64 characters",
        RenameCanvasError::Unavailable => "You can't rename this canvas",
        RenameCanvasError::Failed => "Couldn't rename canvas. Try again.",
    }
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
    ImportStarting,
}

impl Failure {
    fn message(self) -> &'static str {
        match self {
            Self::Limit => "Canvas limit reached",
            Self::Create => "Couldn't create canvas",
            Self::Start => "Canvas didn't start",
            Self::ImportStarting => {
                "Canvas was imported but is not ready. Open it from this list once it starts."
            }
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
    Renaming {
        draft: String,
        error: Option<RenameCanvasError>,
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
    let mut renamed = use_signal(|| None::<RenamedCanvas>);
    let mut saving_name = use_signal(|| false);
    let mut deletion = use_signal(|| None::<Deletion>);
    let mut importing = use_signal(|| None::<String>);
    use_effect(move || {
        let owner = user.read().user.as_ref().map(|user| user.id.clone());
        if importing
            .read()
            .as_ref()
            .is_some_and(|who| Some(who) != owner.as_ref())
        {
            importing.set(None);
        }
    });
    let mut listed = use_resource(move || {
        let user_id = user.read().user.as_ref().map(|user| user.id.clone());
        let revision = renamed.peek().as_ref().map_or(0, |rename| rename.revision);
        async move {
            let user_id = user_id?;
            let canvases = api::list_canvases().await.unwrap_or_default();
            Some((user_id, revision, canvases))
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

    let import_search = search.clone();
    let import_created = use_callback(move |canvas: Canvas| {
        let Some(owner) = importing.peek().clone() else {
            return;
        };
        if user
            .peek()
            .user
            .as_ref()
            .is_none_or(|user| user.id != owner)
        {
            return;
        }
        importing.set(None);
        let ticket = *tickets.peek() + 1;
        tickets.set(ticket);
        menu.set(Menu::Pending {
            name: canvas.name.clone(),
            ticket,
        });
        focus_switch();
        let search = import_search.clone();
        spawn(async move {
            let ready = api::wait_until_ready(&canvas.path).await;
            if user
                .peek()
                .user
                .as_ref()
                .is_none_or(|user| user.id != owner)
            {
                if menu.peek().pending(ticket) {
                    menu.set(Menu::Closed);
                }
                return;
            }
            if ready && menu.peek().pending(ticket) {
                navigate(&home_href(&canvas.path, &search));
                return;
            }
            listed.restart();
            if menu.peek().pending(ticket) {
                menu.set(Menu::Open {
                    failure: Some(Failure::ImportStarting),
                });
            }
        });
    });

    let rename = use_callback(move |(target, draft): (Canvas, String)| {
        let Some(name) = submitted(&draft).filter(|name| *name != target.name) else {
            return;
        };
        if *saving_name.peek() {
            return;
        }
        let Some(user_id) = user.peek().user.as_ref().map(|user| user.id.clone()) else {
            return;
        };
        saving_name.set(true);
        menu.set(Menu::Renaming {
            draft: draft.clone(),
            error: None,
        });
        spawn(async move {
            let result = api::rename_canvas(&name).await.and_then(|row| {
                (row.id == target.id && row.path == target.path)
                    .then_some(row)
                    .ok_or(RenameCanvasError::Failed)
            });
            saving_name.set(false);
            if user
                .peek()
                .user
                .as_ref()
                .is_none_or(|user| user.id != user_id)
            {
                return;
            }
            let editor_open = matches!(*menu.peek(), Menu::Renaming { .. });
            match result {
                Ok(canvas) => {
                    let revision = renamed
                        .peek()
                        .as_ref()
                        .map_or(1, |rename| rename.revision + 1);
                    renamed.set(Some(RenamedCanvas {
                        revision,
                        user_id,
                        canvas,
                    }));
                    if editor_open {
                        menu.set(Menu::Open { failure: None });
                        focus_switch();
                    }
                }
                Err(error) if editor_open => menu.set(Menu::Renaming {
                    draft,
                    error: Some(error),
                }),
                Err(_) => {}
            }
        });
    });

    let user_id = user.read().user.as_ref().map(|user| user.id.clone());
    let canvases = match listed.read().as_ref().and_then(Option::as_ref) {
        Some((owner, revision, canvases)) if user_id.as_ref() == Some(owner) => {
            let mut canvases = canvases.clone();
            if let Some(renamed) = renamed.read().as_ref() {
                renamed.apply(&mut canvases, owner, *revision);
            }
            canvases
        }
        _ => Vec::new(),
    };
    // A confirmation belongs to the same signed-in user and current canvas.
    let delete_rows = canvases.clone();
    let delete_search = search.clone();
    let remove = use_callback(move |_: ()| {
        let user_id = user.peek().user.as_ref().map(|user| user.id.clone());
        let owner = {
            let mut state = deletion.write();
            let Some(state) = state.as_mut() else {
                return;
            };
            if !state.begin(user_id.as_deref(), &delete_rows) {
                return;
            }
            state.user_id.clone()
        };
        let search = delete_search.clone();
        spawn(async move {
            let result = api::delete_canvas().await;
            if user
                .peek()
                .user
                .as_ref()
                .is_none_or(|user| user.id != owner)
            {
                return;
            }
            match result {
                Ok(()) => navigate(&home_href("", &search)),
                Err(error) => {
                    if let Some(state) = deletion.write().as_mut() {
                        state.pending = false;
                        state.error = Some(error);
                    }
                }
            }
        });
    });
    let close_delete = use_callback(move |_: ()| {
        if deletion.peek().as_ref().is_some_and(|state| !state.pending) {
            deletion.set(None);
        }
    });
    let title = title(&canvases);
    let Some(current_name) = current(&canvases).map(|c| c.name.clone()) else {
        return CanvasSwitcher { head: None, title };
    };
    let state = menu();
    let open = state != Menu::Closed;
    let failure = state.failure();
    let target = rename_target(&canvases).cloned();
    let can_rename = target.is_some();
    let delete_target = delete_target(&canvases).cloned();
    let confirmation = deletion().filter(|state| user_id.as_deref() == Some(&state.user_id));
    let import_allowed = can_import_as_new(&canvases);
    let import_open = import_allowed
        && user_id
            .as_ref()
            .is_some_and(|id| importing.read().as_ref() == Some(id));
    let saving = saving_name();
    let links = links(&canvases, &search);
    let rename_prefill = current_name.clone();
    let toggle = move |_| {
        let next = if *menu.peek() == Menu::Closed {
            Menu::Open { failure: None }
        } else {
            Menu::Closed
        };
        menu.set(next);
    };
    let head = rsx! {
        button { id: SWITCH_ID, class: "ui-shell-canvas-switch ui-shell-label", r#type: "button",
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
                        let was_renaming = matches!(*menu.peek(), Menu::Renaming { .. });
                        menu.set(Menu::Closed);
                        if was_renaming {
                            focus_switch();
                        }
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
                    Menu::Renaming { draft, error } if can_rename => {
                        let target = target.expect("current canvas can rename");
                        let save_disabled = saving || submitted(&draft).is_none_or(|name| name == target.name);
                        let submit_target = target;
                        rsx! {
                            form { aria_label: "Rename canvas", aria_busy: saving.to_string(),
                                onsubmit: move |event: FormEvent| {
                                    event.prevent_default();
                                    let draft = match &*menu.peek() {
                                        Menu::Renaming { draft, .. } => draft.clone(),
                                        _ => return,
                                    };
                                    rename.call((submit_target.clone(), draft));
                                },
                                div { class: "ui-shell-canvas-form",
                                    input { class: "ui-shell-canvas-input", r#type: "text", name: "canvas-name",
                                        autocomplete: "off", spellcheck: "false", aria_label: "Canvas name",
                                        value: draft, readonly: saving,
                                        aria_invalid: if error == Some(RenameCanvasError::InvalidName) { "true" },
                                        aria_describedby: error.map(|_| RENAME_ERROR_ID),
                                        onmounted: move |event: MountedEvent| async move {
                                            let _ = event.set_focus(true).await;
                                        },
                                        oninput: move |event: FormEvent| {
                                            if !*saving_name.peek() {
                                                menu.set(Menu::Renaming { draft: event.value(), error: None });
                                            }
                                        },
                                    }
                                }
                                div { class: "ui-shell-canvas-form",
                                    button { class: "ui-shell-menu-action", r#type: "button", disabled: saving,
                                        onclick: move |_| {
                                            menu.set(Menu::Closed);
                                            focus_switch();
                                        },
                                        "Cancel"
                                    }
                                    button { class: "ui-shell-menu-action", r#type: "submit",
                                        disabled: save_disabled, "Save"
                                    }
                                }
                            }
                            if let Some(error) = error {
                                div { id: RENAME_ERROR_ID, class: "ui-shell-menu-error", role: "alert", "{rename_error(error)}" }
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
                        if can_rename {
                            button { class: "ui-shell-menu-action", r#type: "button", disabled: saving,
                                onclick: move |_| menu.set(Menu::Renaming { draft: rename_prefill.clone(), error: None }),
                                span { class: "ui-shell-menu-icon", aria_hidden: "true", "✎" }
                                "Rename canvas"
                            }
                        }
                        if let Some(target) = delete_target {
                            button { class: "ui-shell-menu-action", r#type: "button", disabled: saving,
                                onclick: move |_| {
                                    if let Some(user_id) = user.peek().user.as_ref().map(|user| user.id.clone()) {
                                        deletion.set(Some(Deletion { target: target.clone(), user_id, pending: false, error: None }));
                                    }
                                },
                                span { class: "ui-shell-menu-icon", aria_hidden: "true", "−" }
                                "Remove canvas"
                            }
                        }
                        if import_allowed {
                            button { class: "ui-shell-menu-action", r#type: "button",
                                onclick: move |_| {
                                    if let Some(owner) = user.peek().user.as_ref().map(|user| user.id.clone()) {
                                        menu.set(Menu::Closed);
                                        focus_switch();
                                        importing.set(Some(owner));
                                    }
                                },
                                span { class: "ui-shell-menu-icon", aria_hidden: "true", "↑" }
                                "Import as new canvas"
                            }
                        }
                        button { class: "ui-shell-menu-action", r#type: "button",
                            onclick: move |_| menu.set(Menu::Naming { draft: String::new(), failure: None }),
                            span { class: "ui-shell-menu-icon", aria_hidden: "true", "+" }
                            "New canvas"
                        }
                    },
                }}
                div { role: "status",
                    if saving {
                        div { class: "ui-shell-menu-action ui-shell-canvas-pending", "Renaming…" }
                    }
                }
                if let Some(failure) = failure {
                    div { class: "ui-shell-menu-error", role: "alert", "{failure.message()}" }
                }
            }
        }
        if import_open {
            ImportCanvas {
                on_created: move |canvas| import_created.call(canvas),
                on_cancel: move |_| { importing.set(None); focus_switch(); },
            }
        }
        if let Some(state) = confirmation {
            DialogFrame { id: "production-canvas-remove", title: "Remove canvas?",
                on_close: move |_| close_delete.call(()),
                form { aria_label: "Remove canvas", aria_busy: state.pending.to_string(),
                    onsubmit: move |event: FormEvent| {
                        event.prevent_default();
                        remove.call(());
                    },
                    div { class: "ui-dialog-body",
                        p { "“{state.target.name}” will be removed from use. Its links and invites will stop working." }
                        p { "Recovery data stays on the server and can only be restored as a new canvas." }
                        if state.error == Some(DeleteCanvasError::AlreadyRetired) {
                            p { role: "alert", "This canvas is already removed from use." }
                        } else if state.error.is_some() {
                            p { role: "alert", "Removal wasn't confirmed. This canvas may already be unavailable. No further removal request has been sent." }
                        }
                        if state.pending {
                            p { role: "status", "Removing canvas…" }
                        }
                    }
                    div { class: "ui-dialog-actions",
                        button { r#type: "button", class: "ui-button", disabled: state.pending,
                            onclick: move |_| close_delete.call(()), "Cancel"
                        }
                        if state.error == Some(DeleteCanvasError::AlreadyRetired) {
                            a { class: "ui-button", href: home_href("", &search), "Return to Default" }
                        } else {
                            button { r#type: "submit", class: "ui-button", disabled: state.pending,
                                "Remove canvas from use"
                            }
                        }
                    }
                }
            }
        }
    };
    CanvasSwitcher {
        head: Some(head),
        title,
    }
}

fn focus_switch() {
    if let Some(pill) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id(SWITCH_ID))
        .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = pill.focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(paths: &[(&str, &str)]) -> Vec<Canvas> {
        paths
            .iter()
            .map(|(name, path)| Canvas {
                id: if path.is_empty() {
                    "default"
                } else {
                    path.rsplit('/').next().unwrap()
                }
                .to_owned(),
                name: (*name).to_owned(),
                path: (*path).to_owned(),
                can_rename: false,
                can_delete: false,
                can_import_as_new: false,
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
    fn a_named_canvas_is_identified_in_the_tab_title() {
        let mut canvases = listed(&[("Default", ""), ("Research", "/c/r1")]);
        assert_eq!(title(&canvases).as_deref(), Some("Saturn"));
        canvases[0].name = "Home base".into();
        assert_eq!(title(&canvases).as_deref(), Some("Home base · Saturn"));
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
    fn rename_action_requires_the_current_canvas_capability() {
        let mut canvases = listed(&[("Default", ""), ("Research", "/c/r1")]);
        canvases[1].can_rename = true;
        assert_eq!(rename_target(&canvases), None);
        canvas::with_prefix("/c/r1", || {
            assert_eq!(rename_target(&canvases), Some(&canvases[1]));
        });
        canvas::with_prefix("/c/absent", || assert_eq!(rename_target(&canvases), None));
    }

    #[test]
    fn removal_requires_an_explicit_capability_on_the_current_child() {
        let mut rows = listed(&[("Default", ""), ("Research", "/c/r1"), ("Other", "/c/r2")]);
        rows[0].can_delete = true;
        rows[2].can_delete = true;
        assert_eq!(delete_target(&rows), None);
        canvas::with_prefix("/c/r1", || {
            assert_eq!(delete_target(&rows), None);
            rows[1].can_delete = true;
            assert_eq!(delete_target(&rows), Some(&rows[1]));
            rows[1].id = "default".into();
            assert_eq!(delete_target(&rows), None);
        });
        canvas::with_prefix("/c/missing", || assert_eq!(delete_target(&rows), None));
    }

    #[test]
    fn removal_rechecks_identity_and_capability_and_blocks_duplicate_requests() {
        let mut rows = listed(&[("Research", "/c/r1")]);
        rows[0].can_delete = true;
        let mut state = Deletion {
            target: rows[0].clone(),
            user_id: "owner".into(),
            pending: false,
            error: None,
        };
        canvas::with_prefix("/c/r1", || {
            assert!(!state.begin(None, &rows));
            assert!(!state.begin(Some("member"), &rows));
            rows[0].can_delete = false;
            assert!(!state.begin(Some("owner"), &rows));
            rows[0].can_delete = true;
            rows[0].id = "different".into();
            assert!(!state.begin(Some("owner"), &rows));
            rows[0].id = "r1".into();
            assert!(state.begin(Some("owner"), &rows));
            assert!(state.pending);
            assert!(!state.begin(Some("owner"), &rows));
            // An unconfirmed response permits an explicit, never automatic retry.
            state.pending = false;
            state.error = Some(DeleteCanvasError::Unconfirmed);
            assert!(state.begin(Some("owner"), &rows));
            assert_eq!(state.error, None);
        });
    }

    #[test]
    fn removal_returns_to_known_default_home_without_scoped_path_or_fragment() {
        canvas::with_prefix("/c/r1", || {
            assert_eq!(
                home_href("", "?ui-production=1&keep=two%20words"),
                "/?ui-production=1&keep=two%20words"
            );
            assert_eq!(home_href("", ""), "/");
        });
    }

    #[test]
    fn last_save_overlays_only_an_older_matching_users_row() {
        let mut canvases = listed(&[("Default", ""), ("Research", "/c/r1")]);
        let change = RenamedCanvas {
            revision: 1,
            user_id: "owner".into(),
            canvas: Canvas {
                name: "Research Studio".into(),
                can_rename: true,
                ..canvases[1].clone()
            },
        };
        let before = canvases.clone();
        change.apply(&mut canvases, "other", 0);
        change.apply(&mut canvases, "owner", 1);
        assert_eq!(canvases, before);
        change.apply(&mut canvases, "owner", 0);
        assert_eq!(canvases[0], before[0]);
        assert_eq!(
            canvases[1],
            Canvas {
                name: "Research Studio".into(),
                ..before[1].clone()
            }
        );
    }

    #[test]
    fn only_the_current_canvas_can_offer_import_as_new() {
        let mut rows = listed(&[("Default", ""), ("Child", "/c/r1")]);
        assert!(!can_import_as_new(&rows));
        rows[1].can_import_as_new = true;
        assert!(!can_import_as_new(&rows));
        rows[0].can_import_as_new = true;
        assert!(can_import_as_new(&rows));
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

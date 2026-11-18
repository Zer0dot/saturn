//! "Users & access" on a non-default canvas: its members, an invite link,
//! and owner-only removal. The default canvas is open, so it shows nothing.

use std::collections::BTreeSet;

use dioxus::prelude::*;
use saturn_app_client::canvas;
use saturn_app_client::surfaces::settings::Category;
use saturn_app_client::ui::{ActionButton, ButtonTone};

use super::sections::{SectionSession, SectionsInput};
use crate::net::api;

const INVITE: &str = "canvas:invite";

/// Whether this page shows the section at all.
pub(super) fn shown() -> bool {
    !canvas::is_default()
}

#[derive(Clone, Default)]
struct State {
    session: Option<SectionSession>,
    members: Option<Vec<api::CanvasMember>>,
    loading: bool,
    generation: u64,
    load_error: Option<String>,
    /// `INVITE` or the user id of a member being removed.
    pending: BTreeSet<String>,
    error: Option<String>,
    /// The last invite link, shown only when it could not be copied.
    link: Option<String>,
    /// The button reads "Copied" until the pointer or focus leaves it.
    copied: bool,
}

impl State {
    fn is_owner(&self, user_id: &str) -> bool {
        self.members
            .iter()
            .flatten()
            .any(|member| member.user_id == user_id && member.is_owner())
    }

    /// Starts a load; a later write or load makes this one stale.
    fn start_load(&mut self) -> Option<u64> {
        if self.loading {
            return None;
        }
        self.loading = true;
        self.generation += 1;
        Some(self.generation)
    }

    fn finish_load(&mut self, generation: u64, result: Result<Vec<api::CanvasMember>, String>) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        match result {
            Ok(members) => {
                self.members = Some(members);
                self.load_error = None;
            }
            Err(_) => self.load_error = Some("Could not load members. Try again.".into()),
        }
    }

    fn begin(&mut self, id: &str) -> bool {
        if !self.pending.insert(id.into()) {
            return false;
        }
        // A list read in flight could still contain a member being removed.
        if id != INVITE {
            self.generation += 1;
            self.loading = false;
        }
        self.error = None;
        self.copied = false;
        true
    }

    fn finish_remove(&mut self, user_id: &str, result: Result<(), &'static str>) {
        self.pending.remove(user_id);
        match result {
            Ok(()) => {
                if let Some(members) = &mut self.members {
                    members.retain(|member| member.user_id != user_id);
                }
            }
            Err(error) => self.error = Some(error.into()),
        }
    }

    fn finish_invite(&mut self, link: Option<String>, copied: bool) {
        self.pending.remove(INVITE);
        match link {
            Some(link) => {
                self.copied = copied;
                // Shown only for a manual copy when the clipboard refused.
                self.link = (!copied).then_some(link);
            }
            None => self.error = Some("Could not create an invite link. Try again.".into()),
        }
    }
}

#[derive(Clone)]
struct Controller {
    input: SectionsInput,
    state: Signal<State>,
}

impl Controller {
    fn live(&self) -> bool {
        self.input
            .session
            .as_ref()
            .is_some_and(|session| self.input.accepts(session))
            && self
                .state
                .try_peek()
                .is_ok_and(|state| state.session == self.input.session)
    }

    fn me(&self) -> String {
        self.input
            .session
            .as_ref()
            .map(|session| session.user_id.clone())
            .unwrap_or_default()
    }

    fn load(mut self) {
        if !self.live() {
            return;
        }
        let Some(generation) = self.state.write().start_load() else {
            return;
        };
        spawn(async move {
            let result = api::fetch_canvas_members().await;
            if self.live() {
                self.state.write().finish_load(generation, result);
            }
        });
    }

    fn invite(mut self) {
        if !self.live() || !self.state.write().begin(INVITE) {
            return;
        }
        spawn(async move {
            let invite = api::create_canvas_invite().await;
            if !self.live() {
                return;
            }
            let origin = web_sys::window().and_then(|window| window.location().origin().ok());
            let link = invite
                .ok()
                .zip(origin)
                .map(|(invite, origin)| canvas::invite_url(&origin, &invite.token));
            let copied = match &link {
                Some(link) => copy(link).await,
                None => false,
            };
            if self.live() {
                self.state.write().finish_invite(link, copied);
            }
        });
    }

    fn remove(mut self, member: api::CanvasMember) {
        let name = match label(&member) {
            Label::Name(name) => name,
            Label::Id(id) => format!("user {id}"),
            Label::Unknown => "this user".into(),
        };
        let confirmed = web_sys::window()
            .and_then(|window| {
                window
                    .confirm_with_message(&format!(
                        "Remove {name} from this canvas? They lose access until invited again."
                    ))
                    .ok()
            })
            .unwrap_or(false);
        if !confirmed || !self.live() || !self.state.write().begin(&member.user_id) {
            return;
        }
        spawn(async move {
            let result = api::remove_canvas_member(&member.user_id).await;
            if !self.live() {
                return;
            }
            self.state.write().finish_remove(&member.user_id, result);
            // A failure may mean the list moved on; a dropped first read leaves none.
            if result.is_err() || self.state.peek().members.is_none() {
                self.load();
            }
        });
    }
}

async fn copy(text: &str) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let navigator = window.navigator();
    if !js_sys::Reflect::has(navigator.as_ref(), &"clipboard".into()).unwrap_or(false) {
        return false;
    }
    wasm_bindgen_futures::JsFuture::from(navigator.clipboard().write_text(text))
        .await
        .is_ok()
}

fn uncopy(mut state: Signal<State>) {
    if state.peek().copied {
        state.write().copied = false;
    }
}

/// Characters of the user id shown when the display name is gone.
const SHORT_ID: usize = 8;

/// What a member row shows: the display name, else the start of the user id
/// (the user row is gone; the id is all the member list still has).
#[derive(Debug, PartialEq)]
enum Label {
    Name(String),
    Id(String),
    Unknown,
}

fn label(member: &api::CanvasMember) -> Label {
    if let Some(name) = member.display_name.as_deref().map(str::trim) {
        if !name.is_empty() {
            return Label::Name(name.into());
        }
    }
    match member.user_id.trim() {
        "" => Label::Unknown,
        id => Label::Id(id.chars().take(SHORT_ID).collect()),
    }
}

/// The section's content while "Users & access" is open on a non-default canvas.
pub(super) fn use_members(input: SectionsInput) -> Option<Element> {
    let mut state = use_signal(State::default);
    let controller = Controller {
        input: input.clone(),
        state,
    };
    use_effect({
        let controller = controller.clone();
        use_reactive((&input.session, &input.active), move |(session, active)| {
            if state.peek().session != session {
                state.set(State {
                    session: session.clone(),
                    ..Default::default()
                });
            }
            if shown() && active == Some(Category::Users) {
                controller.clone().load();
            }
        })
    });
    (shown() && input.active == Some(Category::Users)).then(|| view(controller))
}

fn view(controller: Controller) -> Element {
    let state = controller.state.read().clone();
    let me = controller.me();
    let owner = state.is_owner(&me);
    let invite = controller.clone();
    let retry = controller.clone();
    rsx! {
        section { class: "settings-section", id: "settings-access",
            h3 { "Canvas members" }
            if let Some(members) = state.members.clone() {
                for member in members {
                    div { key: "{member.user_id}", class: "ui-setting-row", "data-member": "{member.user_id}",
                        span {
                            match label(&member) {
                                Label::Name(name) => rsx! { "{name}" },
                                Label::Id(id) => rsx! { span { class: "ui-secondary settings-mono", title: "{member.user_id}", "{id}" } },
                                Label::Unknown => rsx! { "Unknown user" },
                            }
                            if member.user_id == me { span { class: "ui-secondary", " (you)" } }
                        }
                        span { class: "ui-actions",
                            span { class: "settings-badge", if member.is_owner() { "Owner" } else { "Member" } }
                            if owner && member.user_id != me {
                                ActionButton { label: "Remove", tone: ButtonTone::Danger, busy: state.pending.contains(&member.user_id),
                                    onclick: { let controller = controller.clone(); let member = member.clone(); move |_| controller.clone().remove(member.clone()) } }
                            }
                        }
                    }
                }
            } else if state.load_error.is_none() {
                p { role: "status", "Loading members…" }
            }
            if let Some(error) = state.load_error.clone() {
                p { class: "ui-error", role: "alert", "{error}" }
                ActionButton { label: "Retry", disabled: state.loading, onclick: move |_| retry.clone().load() }
            }
        }
        section { class: "settings-section", id: "settings-canvas-invite",
            h3 { "Invite" }
            div { class: "ui-actions",
                span { onmouseleave: move |_| uncopy(controller.state), onfocusout: move |_| uncopy(controller.state),
                    ActionButton { label: if state.copied { "Copied" } else { "Copy invite link" }, busy: state.pending.contains(INVITE),
                        onclick: move |_| invite.clone().invite() }
                }
                if let Some(link) = state.link.clone().filter(|_| !state.copied) {
                    input { class: "settings-input settings-mono", readonly: true, aria_label: "Invite link", value: "{link}" }
                }
            }
        }
        if let Some(error) = state.error.clone() { p { class: "ui-error", role: "alert", "{error}" } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: &str, role: &str) -> api::CanvasMember {
        api::CanvasMember {
            user_id: id.into(),
            display_name: Some(id.to_uppercase()),
            role: role.into(),
        }
    }

    #[test]
    fn only_owners_are_owners_and_the_section_stays_off_the_default_canvas() {
        let state = State {
            members: Some(vec![member("ada", "owner"), member("bo", "member")]),
            ..Default::default()
        };
        assert!(state.is_owner("ada"));
        assert!(!state.is_owner("bo"));
        assert!(!state.is_owner("stranger"));
        assert!(!shown());
        assert!(canvas::with_prefix("/c/x", shown));
        let live = super::super::data::live_settings_categories;
        assert!(!live().contains(&Category::Users));
        let on_x = canvas::with_prefix("/c/x", live);
        assert_eq!(on_x[2..4], [Category::Keyboard, Category::Users]);
    }

    #[test]
    fn a_removal_outdates_a_list_read_already_in_flight() {
        let mut state = State {
            members: Some(vec![member("ada", "owner"), member("bo", "member")]),
            ..Default::default()
        };
        let stale = state.start_load().unwrap();
        assert!(state.start_load().is_none(), "one read at a time");
        assert!(state.begin("bo"));
        assert!(!state.begin("bo"), "one removal per member");
        state.finish_remove("bo", Ok(()));
        state.finish_load(
            stale,
            Ok(vec![member("ada", "owner"), member("bo", "member")]),
        );
        let ids: Vec<_> = state
            .members
            .iter()
            .flatten()
            .map(|m| m.user_id.as_str())
            .collect();
        assert_eq!(ids, ["ada"]);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn failed_removal_and_invite_keep_the_list_and_explain() {
        let mut state = State {
            members: Some(vec![member("ada", "owner")]),
            ..Default::default()
        };
        assert!(state.begin("ada"));
        state.finish_remove("ada", Err("A canvas must keep at least one owner."));
        assert_eq!(state.members.as_ref().unwrap().len(), 1);
        assert!(state.error.as_deref().unwrap().contains("owner"));
        assert!(state.begin(INVITE));
        state.finish_invite(None, false);
        assert!(state.link.is_none() && state.error.is_some());
        assert!(state.begin(INVITE));
        state.finish_invite(Some("https://s.test/c/x/#/invite/t".into()), true);
        assert!(state.link.is_none(), "a copied link is not shown");
        assert!(state.copied && state.error.is_none());
        assert!(state.begin(INVITE));
        assert!(!state.copied, "a new invite clears the last Copied");
        state.finish_invite(Some("https://s.test/c/x/#/invite/u".into()), false);
        assert!(
            !state.copied && state.link.is_some(),
            "shown for manual copy"
        );
    }

    #[test]
    fn a_member_without_a_name_shows_the_start_of_their_id() {
        let named = member("ada", "owner");
        assert_eq!(label(&named), Label::Name("ADA".into()));
        for name in [None, Some(""), Some("  ")] {
            let gone = api::CanvasMember {
                user_id: "b0d1e5a7-9c42-4f1e-8a77-2c6f0e9d1b33".into(),
                display_name: name.map(str::to_owned),
                role: "member".into(),
            };
            assert_eq!(label(&gone), Label::Id("b0d1e5a7".into()), "{name:?}");
        }
        let short = api::CanvasMember {
            user_id: "bo".into(),
            display_name: None,
            role: "member".into(),
        };
        assert_eq!(label(&short), Label::Id("bo".into()));
        let blank = api::CanvasMember {
            user_id: " ".into(),
            display_name: None,
            role: "member".into(),
        };
        assert_eq!(label(&blank), Label::Unknown);
    }

    #[test]
    fn an_invite_does_not_drop_the_first_member_list_read() {
        let mut state = State::default();
        let first = state.start_load().unwrap();
        assert!(state.begin(INVITE));
        state.finish_load(first, Ok(vec![member("ada", "owner")]));
        assert_eq!(state.members.as_ref().map(Vec::len), Some(1));
        assert!(!state.loading);
    }
}

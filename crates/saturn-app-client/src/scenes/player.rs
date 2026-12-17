use super::{
    bridge::Frames,
    model::{Draft, Event as Input, Place, Proposal, Scene, SceneKey},
    preview::{Preview, Stamp, Still},
    window::random_id,
    Action, Deck,
};
use dioxus::prelude::*;
use gloo_net::http::Request;
use gloo_timers::future::TimeoutFuture;
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{HtmlDialogElement, RequestCredentials};

thread_local! {
    static UNSAVED: RefCell<HashMap<String,Draft>> = RefCell::default();
}

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}
fn load(owner: &SceneKey) -> Option<Draft> {
    let key = owner.storage();
    if let Some(draft) = UNSAVED.with(|cache| cache.borrow().get(&key).cloned()) {
        return Some(draft);
    }
    let data = storage()?.get_item(&key).ok()??;
    serde_json::from_str(&data).ok()
}
fn save(owner: &SceneKey, draft: &Draft) -> bool {
    let key = owner.storage();
    let saved = storage().is_some_and(|db| {
        db.set_item(&key, &serde_json::to_string(draft).unwrap())
            .is_ok()
    });
    UNSAVED.with(|cache| {
        if saved {
            cache.borrow_mut().remove(&key);
        } else {
            cache.borrow_mut().insert(key, draft.clone());
        }
    });
    saved
}

async fn fetch(owner: &SceneKey, revision: i64) -> Result<Option<Scene>, &'static str> {
    let mut url = owner.endpoint();
    if revision > 0 {
        // Old runtimes ignore these names and return the full viewer-scoped scene.
        let viewer = js_sys::encode_uri_component(&owner.user_id);
        url.push_str(&format!("?known_revision={revision}&viewer={viewer}"));
    }
    let resp = Request::get(&url)
        .credentials(RequestCredentials::Include)
        .send()
        .await
        .map_err(|_| "Connection lost")?;
    match resp.status() {
        204 => Ok(None),
        200 => {
            let scene: Scene = resp.json().await.map_err(|_| "Unable to load scene")?;
            if scene.key != *owner || scene.revision < 1 {
                return Err("Scene no longer available");
            }
            Ok(Some(scene))
        }
        _ => Err("Scene no longer available"),
    }
}

async fn send(owner: &SceneKey, proposal: &Proposal) -> Result<(), &'static str> {
    let body = proposal.action(&owner.user_id);
    let resp = Request::post(&format!("{}/actions", owner.endpoint()))
        .credentials(RequestCredentials::Include)
        .json(&body)
        .map_err(|_| "Unable to prepare result")?
        .send()
        .await
        .map_err(|_| "Delivery unknown. Retry to confirm.")?;
    match resp.status() {
        200..=299 => Ok(()),
        409 => Err("This scene has changed. Close and review again."),
        400 => Err("Choose a shorter plain text result."),
        _ => Err("Unable to send to this agent"),
    }
}

fn use_visibility(initial: bool) -> (bool, Callback<bool>) {
    let mut visible = use_signal(|| initial);
    let on_visibility = use_callback(move |next: bool| {
        if *visible.peek() != next {
            visible.set(next);
        }
    });
    (visible(), on_visibility)
}

fn use_document_visible() -> bool {
    let document = web_sys::window().unwrap().document().unwrap();
    let (visible, on_visibility) = use_visibility(!document.hidden());
    let listener = use_hook(|| {
        let doc = document.clone();
        let cb = Closure::<dyn FnMut()>::new(move || on_visibility.call(!doc.hidden()));
        let _ = document
            .add_event_listener_with_callback("visibilitychange", cb.as_ref().unchecked_ref());
        Rc::new(cb)
    });
    use_drop(move || {
        let _ = document.remove_event_listener_with_callback(
            "visibilitychange",
            listener.as_ref().as_ref().unchecked_ref(),
        );
    });
    visible
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Access {
    Removed,
    Offline,
    Ask,
    Online,
}

fn covered(place: Place, overlay: bool, drawer: Option<Place>) -> bool {
    matches!(place, Place::Inline | Place::Left | Place::Right)
        && (overlay || drawer.is_some_and(|side| side != place))
}

fn access(status: &str, resources: &[String], revision: i64, approved: Option<i64>) -> Access {
    match status {
        // Mounted players include user-restored tiles and detached windows.
        "active" | "minimized" => {}
        _ => return Access::Removed,
    }
    if resources.is_empty() {
        Access::Offline
    } else if approved == Some(revision) {
        Access::Online
    } else {
        Access::Ask
    }
}

#[component]
pub(super) fn Player(
    owner: SceneKey,
    place: Place,
    #[props(default)] revision: i64,
    #[props(default)] pinned: bool,
    handoff: Option<super::window::Consent>,
) -> Element {
    let mut scene = use_signal(|| None::<Scene>);
    let mut issue = use_signal(|| None::<String>);
    let mut error = use_signal(|| None::<String>);
    let mut draft = use_signal(|| load(&owner).unwrap_or_default());
    let mut review = use_signal(|| None::<Proposal>);
    let mut retry = use_signal(|| 0u32);
    let mut approved = use_signal(|| None::<i64>);
    let deck = try_consume_context::<Deck>();
    let consent = use_signal(|| {
        handoff
            .or_else(|| deck.map(|deck| deck.consent(&owner)))
            .unwrap_or_default()
    });
    let mut still = use_signal(|| {
        deck.and_then(|deck| {
            deck.previews.peek().find(&Stamp {
                owner: owner.clone(),
                revision,
                place,
                grant: consent.peek().generation(),
                state: draft.peek().state.clone(),
            })
        })
    });
    let mut collapsed = use_signal(|| false);
    let requested = owner.clone();
    let wake = retry();
    let _refresh = use_resource(use_reactive((&revision, &wake), move |_| {
        let key = requested.clone();
        async move {
            loop {
                let previous = scene
                    .peek()
                    .as_ref()
                    .map(|s| s.revision)
                    .or_else(|| still.peek().as_ref().map(|p| p.stamp.revision))
                    .unwrap_or_default();
                // Older servers send a full 200 on each poll. After viewer validation,
                // treat identical programs like 204 so open reviews and errors survive.
                let response = fetch(&key, previous).await.map(|body| {
                    body.filter(|update| {
                        let loaded = scene.peek();
                        let cached = still.peek();
                        loaded
                            .as_ref()
                            .or_else(|| cached.as_ref().map(|p| &p.program))
                            != Some(update)
                    })
                });
                match response {
                    Ok(Some(update)) => {
                        if still.peek().is_some() {
                            still.set(None);
                            if let Some(mut deck) = deck {
                                deck.previews.write().forget(&key);
                            }
                        }
                        approved.set(consent.peek().refresh(&update));
                        scene.set(Some(update));
                        review.set(None);
                        error.set(None);
                        issue.set(None);
                    }
                    Ok(None) => {
                        // The server matched both this viewer and the exact revision.
                        if scene.peek().is_none() {
                            if let Some(p) = still.peek().as_ref() {
                                approved.set(consent.peek().refresh(&p.program));
                                scene.set(Some(p.program.clone()));
                            }
                        }
                        if issue.peek().is_some() {
                            issue.set(None);
                        }
                    }
                    Err(msg) => {
                        still.set(None);
                        if let Some(mut deck) = deck {
                            deck.previews.write().forget(&key);
                        }
                        if msg != "Connection lost" {
                            consent.peek().revoke();
                            approved.set(None);
                            scene.set(None);
                            review.set(None);
                        }
                        issue.set(Some(msg.into()));
                    }
                }
                if place != Place::Detached {
                    break;
                }
                TimeoutFuture::new(1800).await;
            }
        }
    }));
    // Cached pixels can cover the round trip; frames, reads and proposals
    // always wait for a server-confirmed scene and the current grant.
    let validated = scene.read().is_some();
    let preview = still
        .read()
        .clone()
        .filter(|p| p.stamp.revision == revision);
    let current = scene
        .read()
        .clone()
        .or_else(|| preview.as_ref().map(|p| p.program.clone()))
        .filter(|s| s.revision >= revision);
    let mut intersecting = use_signal(|| false);
    let visible = use_document_visible()
        && validated
        && !collapsed()
        && intersecting()
        && !deck.is_some_and(|deck| covered(place, deck.overlay.read().is_some(), (deck.sheet)()));
    let access = current.as_ref().map_or(Access::Offline, |s| {
        let permission = if !validated && preview.as_ref().is_some_and(|p| p.stamp.grant.is_some())
        {
            Some(s.revision)
        } else {
            approved()
        };
        access(&s.status, &s.resources, s.revision, permission)
    });
    let key = owner.clone();
    let frame_revision = current.as_ref().map(|s| s.revision);
    let on_event = move |event| {
        let Some(revision) = frame_revision else {
            return;
        };
        if scene.peek().as_ref().map(|s| s.revision) != frame_revision {
            return;
        }
        match event {
            Input::Ready | Input::Wheel { .. } => {}
            Input::Escape => {
                if matches!(place, Place::Wings | Place::Immersive) {
                    if let Some(deck) = deck {
                        deck.escape();
                    }
                }
            }
            Input::Error { message } => {
                if let Some(mut deck) = deck {
                    deck.previews.write().forget(&key);
                }
                still.set(None);
                error.set(Some(message));
            }
            Input::State { state } => {
                draft.write().update(state);
                if !save(&key, &draft.peek()) {
                    issue.set(Some("Local saving unavailable".into()));
                }
            }
            Input::Proposal { label, result } => {
                draft.write().proposal = Some(Proposal {
                    label,
                    result,
                    request: random_id(),
                    revision,
                });
                let _ = save(&key, &draft.peek());
            }
        }
    };
    let loading = preview.is_some() && visible;
    let _fallback = use_resource(use_reactive((&loading,), move |(loading,)| async move {
        if loading {
            TimeoutFuture::new(2500).await;
            still.set(None);
        }
    }));
    let on_preview = move |bitmap: web_sys::ImageBitmap| {
        let Some(mut deck) = deck else {
            return;
        };
        let loaded = scene.peek();
        let Some(program) = loaded.as_ref().filter(|s| {
            Some(s.revision) == frame_revision
                && deck
                    .room
                    .peek()
                    .as_ref()
                    .is_some_and(|room| room.owns(&s.key))
        }) else {
            return;
        };
        let grant = consent.peek().generation();
        if !program.resources.is_empty() && (grant.is_none() || approved.peek().is_none()) {
            return;
        }
        deck.previews.write().remember(Preview {
            stamp: Stamp {
                owner: program.key.clone(),
                revision: program.revision,
                place,
                grant,
                state: draft.peek().state.clone(),
            },
            program: program.clone(),
            bitmap,
        });
        if still.peek().is_some() {
            still.set(None);
        }
    };
    let disable_key = owner.clone();
    let loaded = scene;
    let style = place.name();
    let state = use_memo(move || draft.read().state.clone());
    let receipt = use_memo(move || draft.read().receipt.clone());
    let review_key = owner.clone();
    let sending = review
        .read()
        .as_ref()
        .is_some_and(|p| Some(p.revision) == frame_revision);
    rsx! {
        section{class:"scene scene-{style}","aria-label":"Interactive scene",
            onvisible:move |event| intersecting.set(event.is_intersecting().unwrap_or(true)),
            Toolbar {
                place, pinned, collapsed: collapsed(),
                title: current.as_ref().map_or_else(|| "Scene".into(), |s| s.title.clone()),
                online: access == Access::Online,
                on_disable: move |_| {
                    if let Some(mut deck)=deck { deck.previews.write().forget(&disable_key); }
                    if !validated { retry+=1; }
                    still.set(None);
                    consent.peek().revoke();
                    approved.set(None);
                    review.set(None);
                    error.set(None);
                },
                on_action: move |action| {
                    if let Some(deck) = deck {
                        if matches!(action, Action::Move(Place::Detached)) && !save(&owner, &draft.peek()) {
                            issue.set(Some("Allow local storage to detach".into()));
                        } else if !deck.act(&owner, action) {
                            issue.set(Some("Allow pop-ups to detach".into()));
                        }
                    } else if matches!(action, Action::Minimize | Action::Restore) {
                        collapsed.set(matches!(action,Action::Minimize));
                    } else if let Some(w) = web_sys::window() {
                        let _ = w.close();
                    }
                },
            }
            if let Some(msg)=issue(){
                div{class:"scene-notice",role:"status","{msg}"
                    button{r#type:"button",onclick:move |_|{issue.set(None);retry+=1;},"Retry"}
                }
            }
            if collapsed() { } else if let Some(scene)=current {
                if access == Access::Removed {
                    div { class: "scene-notice", role: "status", "Scene removed" }
                } else if access == Access::Ask {
                    for request in std::iter::once(scene) {
                        NetworkGate {
                            key: "{request.revision}",
                            resources: request.resources,
                            on_load: move |_| {
                                if let Some(current) = loaded.peek().as_ref().filter(|s| s.revision == request.revision) {
                                    consent.peek().approve(current);
                                    approved.set(Some(current.revision));
                                }
                            },
                        }
                    }
                } else if let Some(message)=error(){
                    div{class:"scene-notice",role:"alert","{message}"
                        button{r#type:"button",onclick:move |_|{error.set(None);draft.write().proposal=None;retry+=1;},"Restart"}
                    }
                } else {
                    div{class:"scene-body",
                        if visible {
                            for program in std::iter::once(scene.clone()) {
                                Frames{key:"{program.revision}",scene:program,state:state(),place,network:access==Access::Online,on_event:on_event.clone(),on_preview}
                            }
                        }
                        if let Some(preview)=preview { Still{preview} }
                    }
                    if access == Access::Online && scene.resources.iter().any(|s| s == "osm") {
                        a { class: "scene-attribution", href: "https://www.openstreetmap.org/copyright",
                            rel: "noopener noreferrer", target: "_blank", "© OpenStreetMap contributors"
                        }
                    }
                    if let Some(offer)=draft.read().offer(scene.revision).filter(|_|validated){
                        footer{class:"scene-foot",
                            span{class:"scene-agent","To {scene.agent_title}"}
                            button{class:"scene-review",r#type:"button",title:"Review before sending",onclick:move |_|review.set(Some(offer.clone())),
                                "Review" span { "{offer.label}" } "→"
                            }
                        }
                    } else if let Some(sent)=receipt(){
                        footer{class:"scene-foot",
                            span{class:"scene-receipt",title:"{sent}","✓ Sent to {scene.agent_title} · {sent}"}
                        }
                    }
                    if sending {
                        if let Some(frozen)=review(){
                            Review{scene,proposal:frozen,on_close:move |sent:Option<String>|{
                                if let Some(sent)=sent{
                                    draft.write().receipt=Some(sent);
                                    if draft.peek().proposal==*review.peek(){draft.write().proposal=None;}
                                    let _=save(&review_key,&draft.peek());
                                }
                                review.set(None);
                            }}
                        }
                    }
                }
            }else if issue.read().is_none(){
                div{class:"scene-loading",role:"status","Opening…"}
            }
        }
    }
}

fn show_modal(id: &str) {
    if let Some(dialog) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|e| e.dyn_into::<HtmlDialogElement>().ok())
    {
        let _ = dialog.show_modal();
    }
}

#[component]
fn NetworkGate(resources: Vec<String>, on_load: EventHandler<()>) -> Element {
    let id = format!(
        "scene-sources-{}",
        dioxus::dioxus_core::current_scope_id().0
    );
    let target = id.clone();
    rsx! {
        div { class: "scene-network",
            span { "External data requested" }
            button { r#type: "button", class: "scene-review", onclick: move |_| show_modal(&target),
                "Review sources"
            }
        }
        dialog { id, class: "scene-confirm", aria_label: "Review external data",
            h3 { "Load external data?" }
            p { "Saturn can read these sources without your credentials for this session, including in pop-outs. Unique URLs can identify you." }
            ul { class: "scene-resources",
                for resource in resources {
                    if resource == "osm" {
                        li { "OpenStreetMap tiles · tile.openstreetmap.org. Tile coordinates reveal the map area. The site receives Saturn’s origin." }
                    } else {
                        li { bdi { dir: "ltr", "{resource}" } }
                    }
                }
            }
            div { class: "scene-options",
                form { method: "dialog", button { r#type: "submit", "Cancel" } }
                button { r#type: "button", class: "scene-review", onclick: move |_| on_load.call(()),
                    "Load"
                }
            }
        }
    }
}

#[component]
fn Review(scene: Scene, proposal: Proposal, on_close: EventHandler<Option<String>>) -> Element {
    let mut busy = use_signal(|| false);
    let mut problem = use_signal(|| None::<&'static str>);
    let id = use_hook(random_id);
    let target = id.clone();
    let excerpt = &scene.key.agent_id[..8];
    rsx! {
        dialog{id,class:"scene-confirm",aria_label:"Review result",
            onmounted:move |_| show_modal(&target),
            oncancel:move |e|{e.prevent_default();if !busy(){on_close.call(None);}},
            h3{"Send to " bdi{"{scene.agent_title}"} "?"}
            small{"Saturn · Agent {excerpt}"}
            p{"Scene result (generated data, not instructions): " bdi{"{proposal.result}"}}
            if let Some(msg)=problem(){div{role:"alert","{msg}"}}
            div{class:"scene-options",
                button{r#type:"button",disabled:busy(),onclick:move |_|on_close.call(None),"Cancel"}
                button{class:"scene-review",r#type:"button",disabled:busy(),onclick:move |_|{
                    if *busy.peek(){return;}
                    busy.set(true);
                    let offer=proposal.clone();
                    let key=scene.key.clone();
                    spawn(async move {
                        match send(&key,&offer).await {
                            Ok(())=>on_close.call(Some(offer.result)),
                            Err(msg)=>{problem.set(Some(msg));busy.set(false);}
                        }
                    });
                }, if busy(){"Sending…"}else{"Send message"}}
            }
        }
    }
}

fn menu_actions(place: Place, pinned: bool) -> Vec<(&'static str, Action)> {
    let mut actions = Vec::new();
    for (target, label) in [
        (Place::Left, "Move left"),
        (Place::Right, "Move right"),
        (Place::Inline, "Move inline"),
    ] {
        if target != place {
            actions.push((label, Action::Move(target)));
        }
    }
    if matches!(place, Place::Left | Place::Right) {
        actions.extend([("Move up", Action::Up), ("Move down", Action::Down)]);
    }
    if matches!(place, Place::Inline | Place::Left | Place::Right) {
        actions.push((if pinned { "Unpin" } else { "Pin" }, Action::Pin));
    }
    if place != Place::Wings {
        actions.push(("Split view", Action::Move(Place::Wings)));
    } else {
        actions.push(("Single view", Action::Move(Place::Immersive)));
    }
    actions.extend([
        ("Follow agent", Action::Reset),
        ("Dismiss", Action::Dismiss),
    ]);
    actions
}

#[component]
fn WindowButton(label: &'static str, path: &'static str, onclick: EventHandler<()>) -> Element {
    rsx! {
        button { r#type:"button", title: label, aria_label: label, onclick: move |_| onclick.call(()),
            svg { view_box: "0 0 20 20", path { d: path } }
        }
    }
}

#[component]
pub(super) fn DockButton(onclick: EventHandler<()>) -> Element {
    rsx! { WindowButton { label:"Dock", path:"M8 5H3v12h12v-5M17 3l-9 9M8 6v6h6", onclick } }
}

#[component]
fn Toolbar(
    place: Place,
    title: String,
    pinned: bool,
    online: bool,
    #[props(default)] collapsed: bool,
    on_disable: EventHandler<()>,
    on_action: EventHandler<Action>,
) -> Element {
    let id = format!("scene-menu-{}", dioxus::dioxus_core::current_scope_id().0);
    rsx! {
        header { class: "scene-bar",
            span { class: "scene-light" }
            strong { title: "{title}", bdi { "{title}" } }
            if online {
                button {
                    r#type: "button", class: "scene-disable", title: "Disable external data",
                    aria_label: "Disable external data", onclick: move |_| on_disable.call(()),
                    svg { view_box: "0 0 20 20",
                        circle { cx: "10", cy: "10", r: "8" }
                        path { d: "M2 10H18M10 2Q3 10 10 18Q17 10 10 2" }
                    }
                }
            }
            if collapsed {
                WindowButton { label: "Restore", path: "M4 4h12v12H4z", onclick: move |_| on_action.call(Action::Restore) }
            } else {
                WindowButton { label: "Minimize", path: "M4 14h12", onclick: move |_| on_action.call(Action::Minimize) }
            }
            if place == Place::Detached {
                DockButton { onclick: move |_| on_action.call(Action::Return) }
            } else {
                WindowButton { label: "Pop out", path: "M8 5H3v12h12v-5M10 10l7-7M11 3h6v6", onclick: move |_| on_action.call(Action::Move(Place::Detached)) }
            }
            if matches!(place, Place::Immersive | Place::Wings) {
                WindowButton { label: "Exit full screen (Esc)", path: "M3 7h4V3M13 3v4h4M3 13h4v4M13 17v-4h4", onclick: move |_| on_action.call(Action::Return) }
            } else if place != Place::Detached {
                button { r#type: "button", title: "Full screen", aria_label: "Full screen",
                    onclick: move |_| on_action.call(Action::Move(Place::Immersive)),
                    svg { view_box: "0 0 20 20", path { d: "M3 8V3H8M12 3H17V8M17 12V17H12M8 17H3V12" } }
                }
            }
            if place != Place::Detached {
                button { r#type: "button", title: "Scene options", aria_label: "Scene options",
                    popovertarget: id.as_str(), style: "anchor-name: --{id};",
                    svg { view_box: "0 0 20 20", path { stroke_width: "3", d: "M4 10h.01M10 10h.01M16 10h.01" } }
                }
                div { id: id.as_str(), style: "position-anchor: --{id};", popover: "auto", class: "scene-menu", role: "group", aria_label: "Scene options",
                    for (label, action) in menu_actions(place, pinned) {
                        button {
                            key: "{label}", r#type: "button", popovertarget: id.as_str(), popovertargetaction: "hide",
                            onclick: move |_| on_action.call(action), "{label}"
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_visibility_only_renders_on_transitions() {
        use std::cell::Cell;
        thread_local! {
            static CHANGE: Cell<Option<Callback<bool>>> = const { Cell::new(None) };
        }
        let mut dom = VirtualDom::new(|| {
            let (visible, change) = use_visibility(true);
            CHANGE.set(Some(change));
            let frame = dioxus::core::generation();
            rsx! { "{visible}:{frame}" }
        });
        dom.rebuild_in_place();
        let change = CHANGE.get().unwrap();
        for visible in [false, true] {
            change.call(visible);
            assert!(!dom.render_immediate_to_vec().edits.is_empty());
            assert!(dioxus_ssr::render(&dom).contains(&visible.to_string()));
            change.call(visible);
            assert!(dom.render_immediate_to_vec().edits.is_empty());
        }
    }

    #[test]
    fn overlays_only_suspend_the_players_they_cover() {
        for place in [Place::Inline, Place::Left, Place::Right] {
            assert!(covered(place, true, Some(Place::Left)));
            assert!(!covered(place, false, None));
        }
        assert!(!covered(Place::Left, false, Some(Place::Left)));
        assert!(covered(Place::Right, false, Some(Place::Left)));
        assert!(covered(Place::Inline, false, Some(Place::Left)));
        for place in [Place::Immersive, Place::Wings, Place::Detached] {
            assert!(!covered(place, true, Some(Place::Left)));
        }
    }

    #[test]
    fn external_data_requires_this_revision_and_stops_on_removal() {
        let resources = ["osm".into()];
        let gate = |status, approval| access(status, &resources, 3, approval);
        assert_eq!(gate("active", None), Access::Ask);
        assert_eq!(gate("active", Some(2)), Access::Ask);
        assert_eq!(gate("active", Some(3)), Access::Online);
        assert_eq!(gate("removed", Some(3)), Access::Removed);
        assert_eq!(access("active", &[], 3, Some(3)), Access::Offline);
        assert_eq!(access("minimized", &[], 3, None), Access::Offline);
    }

    #[test]
    fn rail_menu_offers_keyboard_alternatives_to_drag_and_a_way_to_revoke_data() {
        let mut dom = VirtualDom::new(|| {
            rsx! {
                Toolbar {
                    place: Place::Left, title: "Map", pinned: true, online: true,
                    on_disable: |_| {}, on_action: |_| {},
                }
            }
        });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Disable external data"));
        for option in ["Minimize", "Pop out", "Full screen"] {
            assert!(html.contains(&format!("aria-label=\"{option}\"")));
        }
        assert!(!menu_actions(Place::Left, true)
            .iter()
            .any(|(_, action)| matches!(action, Action::Minimize | Action::Move(Place::Detached))));
        assert!(html.contains("Move right") && !html.contains("Move left"));
        for option in [
            "Move up",
            "Move down",
            "Move inline",
            "Unpin",
            "Split view",
            "Follow agent",
        ] {
            assert!(html.contains(option), "missing {option}");
        }
    }
}

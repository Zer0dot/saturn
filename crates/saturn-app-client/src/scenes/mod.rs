//! The conversation owns placement. Detached windows outlive selection changes.
mod bridge;
mod engine;
mod geometry;
mod layout;
mod model;
mod player;
mod preview;
mod rails;
mod wheel;
pub use wheel::column_wheel;
mod window;
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use layout::Action;
use layout::*;
pub use model::Place;
use model::*;
use player::{DockButton, Player};
use rails::Widget;
pub use rails::WorkspaceRails;
use std::collections::HashMap;
pub use window::{detached, SceneWindow};
use window::{Consent, Popup};
const STYLE: Asset = asset!("/assets/scenes.css");
const PLAYER_STYLE: Asset = asset!("/assets/scene-player.css");

#[derive(Clone, Copy, PartialEq)]
pub struct Deck {
    room: Signal<Option<Room>>,
    items: Signal<Vec<Item>>,
    recent: Signal<Recent>,
    previews: Signal<preview::Previews>,
    poll_delay: Signal<u32>,
    preferences: Signal<Preferences>,
    tiles: Memo<Vec<Tile>>,
    drawer: Signal<Option<Place>>,
    sheet: Signal<Option<Place>>,
    overlay: Signal<Option<(String, Place)>>,
    consents: Signal<HashMap<SceneKey, Consent>>,
    windows: Signal<Vec<(SceneKey, Popup)>>,
    warning: Signal<bool>,
    reveal: Signal<Option<String>>,
}
impl Deck {
    pub fn show_lane(mut self, place: Place) {
        self.drawer.set((place != Place::Inline).then_some(place));
    }

    fn consent(mut self, owner: &SceneKey) -> Consent {
        self.consents
            .write()
            .entry(owner.clone())
            .or_default()
            .clone()
    }

    fn escape(mut self) -> bool {
        if self.overlay.peek().is_none() {
            return false;
        }
        if web_sys::window()
            .and_then(|w| w.document())
            .is_some_and(|d| {
                ["dialog[open]", ":popover-open"]
                    .iter()
                    .any(|s| d.query_selector(s).ok().flatten().is_some())
            })
        {
            return false;
        }
        self.overlay.set(None);
        true
    }

    fn act(mut self, owner: &SceneKey, action: Action) -> bool {
        let Some(room) = self.room.peek().clone().filter(|r| r.owns(owner)) else {
            return false;
        };
        let id = &owner.scene_id;
        match action {
            Action::Move(Place::Detached) => {
                if let Some((_, popup)) = self.windows.peek().iter().find(|(k, _)| k == owner) {
                    popup.focus();
                    return true;
                }
                let Some(popup) = Popup::open(owner, self.consent(owner)) else {
                    return false;
                };
                self.previews.write().forget(owner);
                self.windows.write().push((owner.clone(), popup));
                self.overlay.set(None);
            }
            Action::Move(to @ (Place::Wings | Place::Immersive)) => {
                self.previews.write().forget(owner);
                self.overlay.set(Some((id.clone(), to)))
            }
            Action::Return => {
                self.windows.write().retain(|(k, p)| {
                    if k == owner {
                        p.dock();
                        false
                    } else {
                        true
                    }
                });
                self.overlay.set(None);
            }
            _ => {
                let mut prefs = self.preferences.peek().clone();
                prefs.change(&self.tiles.peek(), id, action);
                self.warning.set(!prefs.save(&room));
                self.preferences.set(prefs);
                if !matches!(action, Action::Resize(_) | Action::Pin) {
                    self.overlay.set(None);
                }
                if let Action::Move(side) | Action::Drop(side, _) = action {
                    self.drawer.set((side != Place::Inline).then_some(side));
                    self.reveal.set(Some(id.clone()));
                }
            }
        }
        true
    }
    fn popup(&self, owner: &SceneKey) -> Option<Popup> {
        self.windows
            .read()
            .iter()
            .find(|(k, _)| k == owner)
            .map(|(_, p)| p.clone())
    }
    fn expanded(&self, owner: &SceneKey) -> bool {
        self.overlay
            .read()
            .as_ref()
            .is_some_and(|(id, _)| id == &owner.scene_id)
    }
    fn foreground(mut self, tile: &Tile) {
        if let Some(popup) = self.popup(&tile.owner) {
            popup.focus();
            return;
        }
        if tile.mode != Mode::Active {
            self.act(&tile.owner, Action::Restore);
        }
        if tile.place != Place::Inline {
            self.drawer.set(Some(tile.place));
        }
        self.reveal.set(Some(tile.owner.scene_id.clone()));
    }
}

pub fn use_deck(viewer: Option<String>, selected: Option<String>) -> Deck {
    let next = viewer
        .clone()
        .zip(selected.filter(|s| uuid(s)))
        .map(|(user, agent)| Room { user, agent });
    let room = use_signal(|| None::<Room>);
    let preferences = use_signal(Preferences::default);
    let items = use_signal(Vec::<Item>::new);
    let tiles = use_memo(move || {
        room.read()
            .as_ref()
            .map(|r| preferences.read().arrange(r, &items.read()))
            .unwrap_or_default()
    });
    let mut deck = use_context_provider(|| Deck {
        room,
        preferences,
        items,
        previews: Signal::new(preview::Previews::default()),
        recent: Signal::new(Recent::default()),
        poll_delay: Signal::new(0),
        tiles,
        drawer: Signal::new(None),
        sheet: Signal::new(None),
        overlay: Signal::new(None),
        consents: Signal::new(HashMap::new()),
        windows: Signal::new(vec![]),
        warning: Signal::new(false),
        reveal: Signal::new(None),
    });
    let mut session = use_signal(|| viewer.clone());
    if *session.peek() != viewer {
        deck.recent.set(Recent::default());
        deck.previews.set(preview::Previews::default());
        deck.consents.write().clear();
        session.set(viewer.clone());
    }
    if *room.peek() != next {
        let (items, delay) = next
            .as_ref()
            .map(|r| deck.recent.peek().revisit(r, js_sys::Date::now()))
            .unwrap_or_default();
        deck.poll_delay.set(delay);
        deck.items.set(items);
        deck.overlay.set(None);
        deck.drawer.set(None);
        deck.sheet.set(None);
        deck.warning.set(false);
        deck.reveal.set(None);
        deck.preferences
            .set(next.as_ref().map(Preferences::load).unwrap_or_default());
        deck.room.set(next);
    }
    let same_user = |(key, _): &(SceneKey, Popup)| viewer.as_ref() == Some(&key.user_id);
    if !deck.windows.peek().iter().all(same_user) {
        deck.windows.write().retain(|pair| {
            if same_user(pair) {
                true
            } else {
                pair.1.dock();
                false
            }
        });
    }
    deck
}

async fn list(room: &Room) -> Option<Vec<Item>> {
    let url = format!("{}/agents/{}/scenes", crate::canvas::ApiBase, room.agent);
    let resp = gloo_net::http::Request::get(&url)
        .credentials(web_sys::RequestCredentials::Include)
        .send()
        .await
        .ok()?;
    if matches!(resp.status(), 401 | 403 | 404) {
        return Some(vec![]);
    }
    let catalog: Catalog = resp.json().await.ok()?;
    (catalog.user_id == room.user).then_some(catalog.scenes)
}

#[component]
pub fn Studio(mut deck: Deck) -> Element {
    window::use_escape(deck);
    let _catalog = use_resource(move || {
        let selected = (deck.room)();
        async move {
            let Some(current) = selected else { return };
            let delay = *deck.poll_delay.peek();
            if delay != 0 {
                TimeoutFuture::new(delay).await;
            }
            loop {
                if let Some(items) = list(&current).await {
                    if deck.room.peek().as_ref() != Some(&current) {
                        break;
                    }
                    if *deck.items.peek() != items {
                        let exists = |id: &str| {
                            items
                                .iter()
                                .any(|i| i.scene_id == id && i.status != "removed")
                        };
                        if deck
                            .overlay
                            .peek()
                            .as_ref()
                            .is_some_and(|(id, _)| !exists(id))
                        {
                            deck.overlay.set(None);
                        }
                        deck.consents
                            .write()
                            .retain(|k, _| !current.owns(k) || exists(&k.scene_id));
                        deck.windows.write().retain(|(k, p)| {
                            if current.owns(k) && !exists(&k.scene_id) {
                                p.dock();
                                false
                            } else {
                                true
                            }
                        });
                        deck.previews.write().reconcile(&current, &items);
                        deck.items.set(items.clone());
                    }
                    deck.recent
                        .write()
                        .remember(&current, items, js_sys::Date::now());
                }
                let hidden = web_sys::window()
                    .and_then(|w| w.document())
                    .is_some_and(|d| d.hidden());
                TimeoutFuture::new(if hidden { 10000 } else { POLL_MS }).await;
            }
        }
    });
    // Only wake the shell to detect window closes while a popup exists.
    let _popups = use_resource(move || {
        let watching = !deck.windows.read().is_empty();
        async move {
            if !watching {
                return;
            }
            loop {
                TimeoutFuture::new(400).await;
                if deck.windows.peek().iter().any(|(_, p)| p.closed()) {
                    deck.windows.write().retain(|(_, p)| {
                        if p.closed() {
                            p.dock();
                            false
                        } else {
                            true
                        }
                    });
                }
            }
        }
    });
    let overlay = (deck.overlay)().and_then(|(id, place)| {
        deck.tiles
            .read()
            .iter()
            .find(|t| t.owner.scene_id == id)
            .cloned()
            .map(|tile| (tile, place))
    });
    rsx! {
        document::Stylesheet{href:STYLE}
        document::Stylesheet{href:PLAYER_STYLE}
        for (tile,place) in overlay {
            Player{key:"{tile.owner.scene_id}:{place.name()}",owner:tile.owner,place, revision:tile.revision,pinned:tile.pinned}
        }
        if (deck.warning)(){button{class:"workspace-warning",onclick:move |_|deck.warning.set(false),"Layout not saved on this device ×"}}
    }
}

#[component]
pub fn SceneCard(agent_id: String, scene_id: String, title: String, revision: i64) -> Element {
    let deck = use_context::<Deck>();
    let Some(room) = (deck.room)().filter(|r| r.agent == agent_id) else {
        return rsx! {};
    };
    let tile = deck
        .tiles
        .read()
        .iter()
        .find(|t| t.owner.scene_id == scene_id && room.owns(&t.owner))
        .cloned();
    let Some(tile) = tile else {
        return rsx! {small{class:"chat-scene-reference","{title} · v{revision}"}};
    };
    if tile.place == Place::Inline
        && tile.mode == Mode::Active
        && !deck.expanded(&tile.owner)
        && deck.popup(&tile.owner).is_none()
    {
        return rsx! { Widget{key:"{room.user}:{scene_id}",tile} };
    }
    let popup = deck.popup(&tile.owner);
    let label = match (popup.is_some(), tile.mode, tile.place) {
        (true, _, _) => "Show window ↗",
        (_, Mode::Dismissed | Mode::Minimized, _) => "Restore",
        (_, _, Place::Left) => "Show left",
        (_, _, Place::Right) => "Show right",
        _ => "Return",
    };
    let target = tile.clone();
    rsx! {div{class:"scene-link",
        span{class:"scene-light"}
        strong{title:"{tile.title}","{tile.title}"}
        button{r#type:"button",onclick:move |_|{if deck.expanded(&target.owner){deck.act(&target.owner,Action::Return);}else{deck.foreground(&target);}},"{label}"}
        if popup.is_some(){DockButton{onclick:move |_|{deck.act(&tile.owner,Action::Return);}}}
    }}
}

/// Let navigation yield when the first left-hand widget appears.
pub fn use_has_left_widgets() -> bool {
    try_consume_context::<Deck>().is_some_and(|deck| {
        deck.tiles
            .read()
            .iter()
            .any(|tile| tile.place == Place::Left && tile.mode != Mode::Dismissed)
    })
}

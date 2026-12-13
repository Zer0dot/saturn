//! The conversation owns placement. Detached windows outlive selection changes.
mod bridge;
mod engine;
mod geometry;
mod layout;
mod model;
mod player;
mod rails;
mod window;
use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use layout::Action;
use layout::*;
use model::*;
use player::Player;
use rails::Widget;
pub use rails::WorkspaceRails;
use window::Popup;
pub use window::{detached, SceneWindow};
const STYLE: Asset = asset!("/assets/scenes.css");
const PLAYER_STYLE: Asset = asset!("/assets/scene-player.css");

#[derive(Clone, Copy, PartialEq)]
pub struct Deck {
    room: Signal<Option<Room>>,
    items: Signal<Vec<Item>>,
    preferences: Signal<Preferences>,
    tiles: Memo<Vec<Tile>>,
    drawer: Signal<Option<Place>>,
    sheet: Signal<Option<Place>>,
    overlay: Signal<Option<(String, Place)>>,
    windows: Signal<Vec<(SceneKey, Popup)>>,
    warning: Signal<bool>,
    reveal: Signal<Option<String>>,
}
impl Deck {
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
                let Some(popup) = Popup::open(owner) else {
                    return false;
                };
                self.windows.write().push((owner.clone(), popup));
                self.overlay.set(None);
            }
            Action::Move(to @ (Place::Wings | Place::Immersive)) => {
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
        tiles,
        drawer: Signal::new(None),
        sheet: Signal::new(None),
        overlay: Signal::new(None),
        windows: Signal::new(vec![]),
        warning: Signal::new(false),
        reveal: Signal::new(None),
    });
    if *room.peek() != next {
        deck.items.set(vec![]);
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
    let _catalog = use_resource(move || {
        let selected = (deck.room)();
        async move {
            let Some(current) = selected else { return };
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
                        deck.windows.write().retain(|(k, p)| {
                            if current.owns(k) && !exists(&k.scene_id) {
                                p.dock();
                                false
                            } else {
                                true
                            }
                        });
                        deck.items.set(items);
                    }
                }
                let hidden = web_sys::window()
                    .and_then(|w| w.document())
                    .is_some_and(|d| d.hidden());
                TimeoutFuture::new(if hidden { 10000 } else { 2000 }).await;
            }
        }
    });
    use_future(move || async move {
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
        if popup.is_some(){button{r#type:"button",onclick:move |_|{deck.act(&tile.owner,Action::Return);},"Dock"}}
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

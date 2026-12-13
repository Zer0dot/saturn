//! Chat scenes stay bound to their originating agent across placements.
mod bridge;
mod engine;
mod model;
mod player;
mod window;

use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use model::*;
use player::Player;
use window::Popup;
pub use window::{detached, SceneWindow};

const STYLE: Asset = asset!("/assets/scenes.css");

#[derive(Clone, PartialEq)]
struct Stage {
    owner: SceneKey,
    place: Place,
    popup: Option<Popup>,
}

#[derive(Clone, Copy, PartialEq)]
pub struct Deck {
    user: Signal<Option<String>>,
    active: Signal<Option<Stage>>,
}

impl Deck {
    fn dock(mut self) {
        let old = self.active.write().take();
        if let Some(popup) = old.and_then(|s| s.popup) {
            popup.dock();
        }
    }
    fn open(mut self, owner: SceneKey, place: Place) -> bool {
        let popup = if place == Place::Detached {
            let Some(window) = Popup::open(&owner) else {
                return false;
            };
            Some(window)
        } else {
            None
        };
        self.dock();
        self.active.set(Some(Stage {
            owner,
            place,
            popup,
        }));
        true
    }
}

pub fn use_deck(viewer: Option<String>, selected: Option<String>) -> Deck {
    let mut deck = use_context_provider(|| Deck {
        user: Signal::new(viewer.clone()),
        active: Signal::new(None),
    });
    if *deck.user.peek() != viewer {
        deck.dock();
        deck.user.set(viewer);
    }
    let leave = deck
        .active
        .peek()
        .as_ref()
        .is_some_and(|s| s.popup.is_none() && selected.as_ref() != Some(&s.owner.agent_id));
    if leave {
        deck.dock();
    }
    deck
}

#[component]
pub fn Studio(deck: Deck) -> Element {
    let stage = deck.active.read().clone();
    rsx! {
        document::Stylesheet{href:STYLE}
        if let Some(stage)=stage {
            if let Some(popup)=stage.popup {
                LinkWatch{key:"{stage.owner.scene_id}", popup,deck}
            } else {
                Player{ key:"{stage.owner.scene_id}:{stage.place.name()}",owner:stage.owner, place:stage.place }
            }
        }
    }
}

#[component]
fn LinkWatch(popup: Popup, deck: Deck) -> Element {
    use_future(move || {
        let popup = popup.clone();
        async move {
            while !popup.closed() {
                TimeoutFuture::new(250).await;
            }
            if deck.active.peek().as_ref().and_then(|s| s.popup.as_ref()) == Some(&popup) {
                deck.dock();
            }
        }
    });
    rsx! {}
}

#[component]
pub fn SceneCard(agent_id: String, scene_id: String, title: String, revision: i64) -> Element {
    let deck = use_context::<Deck>();
    let Some(user_id) = deck.user.read().clone() else {
        return rsx! {};
    };
    let owner = SceneKey {
        agent_id,
        scene_id,
        user_id,
    };
    if !owner.valid() || revision < 1 {
        return rsx! {};
    }
    let stage = deck.active.read().clone().filter(|s| s.owner == owner);
    rsx! {
        if let Some(stage)=stage {
            div{class:"scene-link",
                span{class:"scene-light"}
                strong{"{title}"}
                if let Some(popup)=stage.popup {
                    button{r#type:"button",onclick:move |_|popup.focus(),"Show window ↗"}
                } else {
                    span{"In studio"}
                }
                button{r#type:"button",onclick:move |_|deck.dock(),"Dock in chat"}
            }
        } else {
            Player{key:"{owner.user_id}:{owner.agent_id}:{owner.scene_id}",owner,place:Place::Inline,revision}
        }
    }
}

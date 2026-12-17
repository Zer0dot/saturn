use super::{geometry::use_geometry, *};
const MIN_RAIL: i32 = 246;

fn element(id: &str) -> Option<web_sys::Element> {
    web_sys::window()?.document()?.get_element_by_id(id)
}
fn capture(id: &str, e: &PointerEvent) {
    if let Some(el) = element(id) {
        let _ = el.set_pointer_capture(e.pointer_id());
    }
}
fn widget(id: &str) -> String {
    format!("workspace-{id}")
}

#[component]
pub fn WorkspaceRails(#[props(default)] dock: Option<(Place, Element)>) -> Element {
    let Some(deck) = try_consume_context::<Deck>() else {
        return rsx! {};
    };
    let room = (deck.room)();
    rsx! {
        if let Some(room) = room {
            Rails{key:"{room.user}:{room.agent}",deck,dock}
        } else if dock.is_some() {
            Rails{deck,dock}
        }
    }
}
#[component]
fn Rails(mut deck: Deck, dock: Option<(Place, Element)>) -> Element {
    let mut bounds = use_geometry();
    let drawer = (deck.drawer)();
    let tiles = (deck.tiles)();
    let visible = tiles
        .iter()
        .filter(|t| t.mode != Mode::Dismissed && t.place != Place::Inline);
    // Classic chat is pinned to the right edge. Use the free canvas beside it
    // for both columns if possible, otherwise expose the right drawer.
    if bounds.end > 0 && visible.clone().any(|t| t.place == Place::Right) {
        let both = visible.clone().any(|t| t.place == Place::Left);
        if !both || bounds.left >= 2 * MIN_RAIL {
            bounds.right = if both { bounds.left / 2 } else { bounds.left };
            bounds.left -= bounds.right;
        }
    }
    let rails = [
        (Place::Left, bounds.left, bounds.start),
        (Place::Right, bounds.right, bounds.end),
    ];
    let occupied = |side| {
        dock.as_ref().is_some_and(|(place, _)| *place == side)
            || visible.clone().any(|t| t.place == side)
    };
    let open = rails
        .iter()
        .any(|(side, width, _)| drawer == Some(*side) && *width < MIN_RAIL && occupied(*side));
    let geometry = format!("top:{}px;bottom:{}px", bounds.top, bounds.bottom);
    use_effect(move || {
        if let Some(id) = (deck.reveal)() {
            if let Some(el) = element(&widget(&id)) {
                el.scroll_into_view_with_bool(true);
                deck.reveal.set(None);
            }
        }
    });
    use_effect(use_reactive(
        (&open, &drawer),
        move |(active, requested)| {
            let sheet = requested.filter(|_| active);
            if *deck.sheet.peek() != sheet {
                deck.sheet.set(sheet);
            }
            if !active && deck.drawer.peek().is_some() {
                deck.drawer.set(None);
            }
        },
    ));
    rsx! {
        if open {button{class:"workspace-shade",r#type:"button",aria_label:"Close widgets",onclick:move |_|deck.drawer.set(None)}}
        for (side,width,inset) in rails {
            if occupied(side){
                Lane{key:"{side.name()}",side,width,inset,extra:dock.as_ref().filter(|(place,_)| *place==side).map(|(_,view)|view.clone()),geometry:geometry.clone(),drawer:drawer==Some(side),tiles:visible.clone().filter(|t|t.place==side).cloned().collect::<Vec<_>>()}
            }
        }
    }
}
#[component]
fn Lane(
    side: Place,
    width: i32,
    inset: i32,
    geometry: String,
    drawer: bool,
    tiles: Vec<Tile>,
    extra: Option<Element>,
) -> Element {
    let mut deck = use_context::<Deck>();
    let name = side.name();
    let compact = width < MIN_RAIL;
    let display = if compact {
        "workspace-sheet"
    } else {
        "workspace-rail"
    };
    let offset = if compact {
        ";top:0;bottom:0".to_string()
    } else {
        format!(";{name}:{inset}px;width:{width}px")
    };
    // Reparenting an iframe during a keyed reorder reloads its document.
    // Keep DOM order stable and move the existing surfaces visually.
    let count = tiles.len() + usize::from(extra.is_some());
    let mut ordered: Vec<_> = tiles.into_iter().enumerate().collect();
    ordered.sort_by(|(_, a), (_, b)| a.owner.scene_id.cmp(&b.owner.scene_id));
    let title = if side == Place::Left {
        "Left widgets"
    } else {
        "Right widgets"
    };
    let mark = if side == Place::Left { "›" } else { "‹" };
    rsx! {
        if compact && !drawer {
            button{r#type:"button",class:"workspace-tab workspace-{name}",title,aria_label:"{title} ({count})",onclick:move |_|deck.drawer.set(Some(side)),"{count}" b{"{mark}"}}
        }else{
            aside{id:"workspace-lane-{name}",class:"workspace-lane {display} workspace-{name}",aria_label:title,style:"{geometry}{offset}",
                onkeydown:move |e|if e.key()==Key::Escape{deck.drawer.set(None)},
                if compact {header{strong{"{title}"}button{r#type:"button",onclick:move |_|deck.drawer.set(None),"Back to chat"}}}
                {extra}
                for (index,tile) in ordered {Widget{key:"{tile.owner.scene_id}",tile,index}}
            }
        }
    }
}

#[component]
pub(super) fn Widget(tile: Tile, #[props(default)] index: usize) -> Element {
    let deck = use_context::<Deck>();
    let id = widget(&tile.owner.scene_id);
    let popup = deck.popup(&tile.owner);
    let expanded = deck.expanded(&tile.owner);
    let minimized = tile.mode == Mode::Minimized;
    let active = !expanded && popup.is_none() && !minimized;
    let height = tile.height;
    let side = tile.place.name();
    let label = if popup.is_some() {
        "Show ↗"
    } else if expanded {
        "Return"
    } else {
        "Restore"
    };
    let key = tile.owner.clone();
    let target = tile.clone();
    rsx! {
        div{id,class:"workspace-widget workspace-{side}","data-active":"{active}",style:"--widget-height:{height}px;order:{index}",
            if active {
                Player{owner:tile.owner.clone(),place:tile.place,revision:tile.revision,pinned:tile.pinned}
                Resize{owner:key,height,index}
            }else{
                div{class:"scene-link",
                    strong{title:"{tile.title}","{tile.title}"}
                    button{r#type:"button",onclick:move |_|if expanded{deck.act(&target.owner,Action::Return);}else{deck.foreground(&target);},"{label}"}
                    if popup.is_some(){DockButton{onclick:move |_|{deck.act(&key,Action::Return);}}}
                }
            }
            if active || minimized {Grip{owner:tile.owner}}
        }
    }
}

#[component]
fn Resize(owner: SceneKey, height: i32, index: usize) -> Element {
    let deck = use_context::<Deck>();
    let mut drag = use_signal(|| None::<(i32, i32)>);
    let id = widget(&owner.scene_id);
    let grip = format!("height-{id}");
    let start = grip.clone();
    let preview = id.clone();
    let adjust = owner.clone();
    rsx! {
        div{id:grip,class:"workspace-resize",role:"slider",tabindex:0,aria_label:"Widget height",aria_valuemin:"180",aria_valuemax:"1200",aria_valuenow:"{height}",
            onpointerdown:move|e:PointerEvent|{capture(&start,&e);drag.set(Some((e.pointer_id(),e.client_coordinates().y as i32)));},
            onpointermove:move|e:PointerEvent|if let Some((_,y))=drag().filter(|(i,_)|*i==e.pointer_id()){
                let h=(height+e.client_coordinates().y as i32-y).clamp(180,1200);
                if let Some(el)=element(&preview){let _=el.set_attribute("style",&format!("--widget-height:{h}px;order:{index}"));}
            },
            onpointerup:move|e:PointerEvent|if let Some((_,y))=drag().filter(|(i,_)|*i==e.pointer_id()){
                drag.set(None);deck.act(&owner,Action::Resize(height+e.client_coordinates().y as i32-y));
            },
            onpointercancel:move |_|{drag.set(None);if let Some(el)=element(&id){let _=el.set_attribute("style",&format!("--widget-height:{height}px;order:{index}"));}},
            onkeydown:move |e|{let delta=match e.key(){Key::ArrowUp=>32,Key::ArrowDown=>-32,_=>return};e.prevent_default();deck.act(&adjust,Action::Resize(height+delta));}
        }
    }
}

fn drop_at(deck: Deck, owner: &SceneKey, x: f64, y: f64) -> (Place, usize) {
    let width = web_sys::window()
        .and_then(|w| w.inner_width().ok())
        .and_then(|v| v.as_f64())
        .unwrap_or_default();
    for side in [Place::Left, Place::Right] {
        if let Some(el) = element(&format!("workspace-lane-{}", side.name())) {
            let rect = el.get_bounding_client_rect();
            if x >= rect.left() && x <= rect.right() {
                let slot = deck
                    .tiles
                    .peek()
                    .iter()
                    .filter(|t| t.place == side && &t.owner != owner && t.mode != Mode::Dismissed)
                    .filter_map(|t| element(&widget(&t.owner.scene_id)))
                    .filter(|el| {
                        let r = el.get_bounding_client_rect();
                        y > r.top() + r.height() / 2.
                    })
                    .count();
                return (side, slot);
            }
        } else if (side == Place::Left && x < width * 0.23)
            || (side == Place::Right && x > width * 0.77)
        {
            return (side, 0);
        }
    }
    (Place::Inline, 0)
}
#[component]
fn Grip(owner: SceneKey) -> Element {
    let deck = use_context::<Deck>();
    let mut pointer = use_signal(|| None::<i32>);
    let mut hint = use_signal(|| None::<String>);
    let grip = format!("move-{}", owner.scene_id);
    let start = grip.clone();
    let target = owner.clone();
    rsx! {
        div{id:grip,class:"workspace-grip",title:"Drag to move",aria_hidden:"true",
            onpointerdown:move|e:PointerEvent|{capture(&start,&e);pointer.set(Some(e.pointer_id()));},
            onpointermove:move|e:PointerEvent|if pointer()==Some(e.pointer_id()){
                let p=e.client_coordinates();let (place,n)=drop_at(deck,&target,p.x,p.y);
                let text=if place==Place::Inline{"In chat".into()}else{format!("{} · {}",place.name(),n+1)};
                hint.set(Some(text));
            },
            onpointercancel:move |_|{pointer.set(None);hint.set(None);},
            onpointerup:move|e:PointerEvent|if pointer()==Some(e.pointer_id()){
                pointer.set(None);if hint().is_some(){hint.set(None);let p=e.client_coordinates();let (place,n)=drop_at(deck,&owner,p.x,p.y);deck.act(&owner,Action::Drop(place,n));}
            },
            "⠿"
        }
        if let Some(msg)=hint(){div{class:"workspace-hint","{msg}"}}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_alone_opens_either_compact_lane_and_leaves_no_empty_tab() {
        fn root() -> Element {
            let deck = use_deck(None, None);
            let side = use_signal(|| Place::Left);
            INPUT.set(Some((deck, side)));
            let dock = (side() != Place::Inline).then(|| (side(), rsx! { strong { "Work map" } }));
            rsx! { WorkspaceRails { dock } }
        }
        thread_local! {
            static INPUT: std::cell::Cell<Option<(Deck, Signal<Place>)>> = const { std::cell::Cell::new(None) };
        }
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let (deck, mut side) = INPUT.get().unwrap();
        let tab = dioxus_ssr::render(&dom);
        assert!(tab.contains("Left widgets (1)"));
        for target in [Place::Left, Place::Right, Place::Inline] {
            dom.in_runtime(|| {
                side.set(target);
                deck.show_lane(target);
            });
            dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
            let html = dioxus_ssr::render(&dom);
            if target == Place::Inline {
                assert!(!html.contains("widgets") && !html.contains("Work map"));
            } else {
                assert!(html.contains(&format!("workspace-lane-{}", target.name())));
                assert_eq!(html.matches("Work map").count(), 1);
            }
        }
    }
}

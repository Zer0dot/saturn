use super::{
    bridge::Frames,
    model::{Draft, Event as Input, Place, Proposal, Scene, SceneKey},
    window::random_id,
    Deck,
};
use dioxus::prelude::*;
use gloo_net::http::Request;
use gloo_timers::future::TimeoutFuture;
use std::{cell::RefCell, collections::HashMap};
use wasm_bindgen::JsCast;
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
        url.push_str(&format!("?revision={revision}"));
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

#[component]
pub(super) fn Player(owner: SceneKey, place: Place, #[props(default)] revision: i64) -> Element {
    let mut scene = use_signal(|| None::<Scene>);
    let mut issue = use_signal(|| None::<String>);
    let mut error = use_signal(|| None::<String>);
    let mut draft = use_signal(|| load(&owner).unwrap_or_default());
    let mut review = use_signal(|| None::<Proposal>);
    let mut retry = use_signal(|| 0u32);
    let deck = try_consume_context::<Deck>();
    let requested = owner.clone();
    let wake = retry();
    let _refresh = use_resource(use_reactive((&revision, &wake), move |_| {
        let key = requested.clone();
        async move {
            loop {
                let previous = scene.peek().as_ref().map_or(0, |s| s.revision);
                match fetch(&key, previous).await {
                    Ok(Some(update)) => {
                        scene.set(Some(update));
                        review.set(None);
                        error.set(None);
                        issue.set(None);
                    }
                    Ok(None) => {
                        if issue.peek().is_some() {
                            issue.set(None);
                        }
                    }
                    Err(msg) => {
                        if msg != "Connection lost" {
                            scene.set(None);
                            review.set(None);
                        }
                        issue.set(Some(msg.into()));
                    }
                }
                if place == Place::Inline {
                    break;
                }
                TimeoutFuture::new(1800).await;
            }
        }
    }));
    let current = scene.read().clone();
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
            Input::Ready => {}
            Input::Error { message } => error.set(Some(message)),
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
            Toolbar{place,title:current.as_ref().map_or_else(||"Studio".into(),|s|s.title.clone()),
                on_move:move |to:Place|{
                    if let Some(deck)=deck {
                        if to==Place::Inline {deck.dock();}
                        else if to==Place::Detached && !save(&owner,&draft.peek()){issue.set(Some("Allow local storage to detach".into()));}
                        else if !deck.open(owner.clone(),to){issue.set(Some("Allow pop-ups to detach".into()));}
                    }else if let Some(w)=web_sys::window(){let _=w.close();}
                }
            }
            if let Some(msg)=issue(){
                div{class:"scene-notice",role:"status","{msg}"
                    button{r#type:"button",onclick:move |_|{issue.set(None);retry+=1;},"Retry"}
                }
            }
            if let Some(scene)=current {
                if let Some(message)=error(){
                    div{class:"scene-notice",role:"alert","{message}"
                        button{r#type:"button",onclick:move |_|{error.set(None);draft.write().proposal=None;retry+=1;},"Restart"}
                    }
                } else {
                    div{class:"scene-body",
                        for program in std::iter::once(scene.clone()) {
                            Frames{key:"{program.revision}",scene:program,state:state(),place,on_event:on_event.clone()}
                        }
                    }
                    if let Some(offer)=draft.read().offer(scene.revision){
                        footer{class:"scene-foot",
                            span{class:"scene-agent","To {scene.agent_title}"}
                            button{class:"scene-review",r#type:"button",title:"Review before sending",onclick:move |_|review.set(Some(offer.clone())),"Review · {offer.label} →"}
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

#[component]
fn Toolbar(place: Place, title: String, on_move: EventHandler<Place>) -> Element {
    rsx! {
        header{class:"scene-bar",
            span{class:"scene-light"}
            strong{title:"{title}","{title}"}
            if place!=Place::Detached {
                if place!=Place::Wings {
                    button{r#type:"button",class:"scene-unfold",title:"Open studio",onclick:move |_|on_move.call(Place::Wings),"Open studio"}
                }
                if place!=Place::Immersive {
                    button{r#type:"button",title:"Full screen",aria_label:"Full screen",onclick:move |_|on_move.call(Place::Immersive),
                        svg{view_box:"0 0 20 20",path{d:"M3 8V3H8M12 3H17V8M17 12V17H12M8 17H3V12"}}
                    }
                }
                button{r#type:"button",title:"Detach window",aria_label:"Detach window",onclick:move |_|on_move.call(Place::Detached),
                    svg{view_box:"0 0 20 20",path{d:"M8 4H3V17H16V12M10 10L17 3M11 3H17V9"}}
                }
            }
            if place!=Place::Inline {
                button{r#type:"button",onclick:move |_|on_move.call(Place::Inline),"Dock in chat"}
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
            onmounted:move |_|{
                if let Some(dialog)=web_sys::window().and_then(|w|w.document()).and_then(|d|d.get_element_by_id(&target)).and_then(|e|e.dyn_into::<HtmlDialogElement>().ok()) {let _=dialog.show_modal();}
            },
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

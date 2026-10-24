mod choices;
mod model;
mod view;

use super::sections::{SectionGuardCommand, SectionTarget, SectionsInput};
use crate::{
    models::{ModelsState, TierModelsState},
    production::contract::{CreateCommitted, CreateControls, CreateOptions, CreateTarget},
};
use dioxus::prelude::*;
use model::Draft;

pub(super) struct PrecreateOutput {
    pub overlays: Element,
    pub on_open: EventHandler<()>,
    pub resolve_create: Callback<CreateTarget, Option<CreateOptions>>,
    pub on_create_committed: EventHandler<CreateCommitted>,
    pub targets: Vec<SectionTarget>,
    pub read_targets: Callback<(), Vec<SectionTarget>>,
    pub on_guard: Callback<SectionGuardCommand, bool>,
}

#[derive(Clone)]
struct Current {
    input: SectionsInput,
    controls: CreateControls,
}

impl Current {
    fn accepts(&self, target: &CreateTarget) -> bool {
        self.controls.target.as_ref() == Some(target)
            && self.input.session.as_ref().is_some_and(|session| {
                session.user_id == target.user_id && self.input.accepts(session)
            })
    }
}

pub(super) fn use_precreate(input: SectionsInput, controls: CreateControls) -> PrecreateOutput {
    let mut draft = use_signal(Draft::default);
    let mut current = use_signal(|| Current {
        input: input.clone(),
        controls: controls.clone(),
    });
    current.set(Current {
        input: input.clone(),
        controls: controls.clone(),
    });
    let target = controls.target.clone();
    let session = input.session.clone();
    use_effect(use_reactive(
        (&target, &session),
        move |(target, session)| {
            let Some(session) = session else {
                draft.set(Draft::default());
                return;
            };
            if draft
                .peek()
                .target
                .as_ref()
                .is_some_and(|target| target.user_id != session.user_id)
            {
                draft.set(Draft::default());
            }
            if let Some(target) = target {
                let mut value = draft.write();
                let open = value.open;
                value.select(target);
                value.open = open;
            }
        },
    ));
    let resolve_create = Callback::new(move |target: CreateTarget| {
        let active = current.try_peek().ok()?;
        if !active.accepts(&target) {
            return None;
        }
        let mut value = draft.try_write().ok()?;
        value.select(target.clone());
        if !value.valid() {
            return None;
        }
        value.options(&target)
    });
    let on_create_committed = EventHandler::new(move |completion: CreateCommitted| {
        let Ok(active) = current.try_peek() else {
            return;
        };
        let Some(session) = active.input.session.as_ref() else {
            return;
        };
        if session.user_id != completion.target.user_id || !active.input.accepts(session) {
            return;
        }
        drop(active);
        if let Ok(mut draft) = draft.try_write() {
            draft.committed(&completion);
        }
    });
    let on_open = EventHandler::new(move |_| {
        let active = current.peek();
        if !active
            .input
            .session
            .as_ref()
            .is_some_and(|session| active.input.accepts(session))
        {
            return;
        }
        let mut value = draft.write();
        if let Some(target) = active
            .controls
            .target
            .clone()
            .filter(|target| active.accepts(target))
        {
            value.select(target);
        }
        value.open = true;
    });
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();
    let read_targets = Callback::new(move |_| {
        let Ok(active) = current.try_peek() else {
            return vec![];
        };
        let Ok(value) = draft.try_peek() else {
            return vec![];
        };
        let valid = value
            .target
            .as_ref()
            .is_some_and(|target| active.accepts(target));
        vec![value.guard_target(valid, active.controls.pending)]
    });
    let on_guard = Callback::new(move |command| {
        if !matches!(command,SectionGuardCommand::Discard(ref id) if id=="precreate") {
            return false;
        }
        let Ok(active) = current.try_peek() else {
            return false;
        };
        if active.controls.pending {
            return false;
        }
        let Ok(mut value) = draft.try_write() else {
            return false;
        };
        value.reset();
        value.open = false;
        true
    });
    let value = draft.read();
    let render = Current { input, controls };
    let valid = value
        .target
        .as_ref()
        .is_some_and(|target| render.accepts(target));
    let targets = vec![value.guard_target(valid, render.controls.pending)];
    drop(value);
    PrecreateOutput {
        overlays: rsx! {view::PrecreateView {draft,current,models:models.read().clone(),tiers:tiers.read().clone()}},
        on_open,
        resolve_create,
        on_create_committed,
        targets,
        read_targets,
        on_guard,
    }
}

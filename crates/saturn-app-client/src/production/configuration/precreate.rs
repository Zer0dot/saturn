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
    let resolve_create = use_callback(move |target: CreateTarget| {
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
    let on_create_committed = use_callback(move |completion: CreateCommitted| {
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
    let on_open = use_callback(move |_| {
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
    let read_targets = use_callback(move |_| {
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
    let on_guard = use_callback(move |command| {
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

#[cfg(test)]
mod callback_tests {
    use super::super::sections::SectionSession;
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Clone, Copy, PartialEq)]
    struct Handles {
        resolve: Callback<CreateTarget, Option<CreateOptions>>,
        committed: EventHandler<CreateCommitted>,
        open: EventHandler<()>,
        targets: Callback<(), Vec<SectionTarget>>,
        guard: Callback<SectionGuardCommand, bool>,
    }
    thread_local! {
        static TARGET: RefCell<CreateTarget> = RefCell::new(target("a", 1));
        static HANDLES: Cell<Option<Handles>> = const { Cell::new(None) };
    }
    fn target(user: &str, epoch: u64) -> CreateTarget {
        CreateTarget {
            user_id: user.into(),
            epoch,
            new_key: format!("new-{user}-{epoch}"),
        }
    }
    fn root() -> Element {
        use_context_provider(|| Signal::new(ModelsState::default()));
        use_context_provider(|| Signal::new(TierModelsState::default()));
        let target = TARGET.with(|current| current.borrow().clone());
        let session = SectionSession {
            user_id: target.user_id.clone(),
            epoch: target.epoch,
        };
        let input = SectionsInput {
            session: Some(session),
            active: None,
            is_current: use_callback(|expected: SectionSession| {
                TARGET.with(|current| {
                    let current = current.borrow();
                    expected.user_id == current.user_id && expected.epoch == current.epoch
                })
            }),
        };
        let controls = CreateControls {
            target: Some(target),
            pending: false,
            error: None,
            on_create_only: use_callback(|_| {}),
        };
        let output = use_precreate(input, controls);
        HANDLES.with(|slot| {
            slot.set(Some(Handles {
                resolve: output.resolve_create,
                committed: output.on_create_committed,
                open: output.on_open,
                targets: output.read_targets,
                guard: output.on_guard,
            }))
        });
        rsx! {}
    }

    #[test]
    fn callback_retention_precreate_keeps_handles_and_rejects_stale_session_completion() {
        let a = target("a", 1);
        TARGET.with(|slot| *slot.borrow_mut() = a.clone());
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let first = HANDLES.with(Cell::get).unwrap();
        let old = first.resolve.call(a.clone()).unwrap();
        let b = target("b", 2);
        TARGET.with(|slot| *slot.borrow_mut() = b.clone());
        for _ in 0..1_000 {
            dom.mark_dirty(ScopeId::APP);
            dom.render_immediate_to_vec();
            assert!(HANDLES.with(Cell::get) == Some(first));
            assert!(first.resolve.call(a.clone()).is_none());
            assert!(first.resolve.call(b.clone()).is_some());
        }
        let before = first.resolve.call(b.clone()).unwrap();
        first.committed.call(CreateCommitted {
            target: a,
            revision: old.revision,
            agent_id: "old".into(),
        });
        assert_eq!(first.resolve.call(b.clone()), Some(before.clone()));
        first.committed.call(CreateCommitted {
            target: b.clone(),
            revision: before.revision,
            agent_id: "new".into(),
        });
        assert!(first.resolve.call(b).unwrap().revision > before.revision);
        drop(dom);
        HANDLES.with(|slot| slot.set(None));
    }
}

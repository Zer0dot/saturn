use super::*;
use crate::models::{ModelsState, TierModelsState};
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};

fn edit(mut draft: Signal<Draft>, current: Signal<Current>, apply: impl FnOnce(&mut Draft)) {
    let active = current.peek();
    let Some(target) = active.controls.target.as_ref() else {
        return;
    };
    if !active.accepts(target) || active.controls.pending {
        return;
    }
    let mut value = draft.write();
    if value.target.as_ref() != Some(target) {
        return;
    }
    apply(&mut value);
    value.revision = value.revision.wrapping_add(1);
}

#[component]
pub(super) fn PrecreateView(draft: Signal<Draft>, current: Signal<Current>) -> Element {
    let models = use_context::<Signal<ModelsState>>();
    let tiers = use_context::<Signal<TierModelsState>>();
    let close = use_callback(move |_: ()| {
        if !current.peek().controls.pending {
            let mut draft = draft;
            draft.write().open = false;
        }
    });
    let value = draft.read().clone();
    if !value.open {
        return rsx! {};
    }
    let active = current.read().clone();
    let target = value.target.clone();
    let valid = target.as_ref().is_some_and(|target| active.accepts(target));
    let pending = active.controls.pending;
    let disabled = pending || !valid;
    let dirty = value.dirty();
    let draft_valid = value.valid();
    let model = value.model.clone().unwrap_or_default();
    let effort = value.effort.clone().unwrap_or_default();
    let (models, tiers) = (models.read(), tiers.read());
    let choices = super::choices::model_choices(
        tiers.effective_model(None),
        &[
            ("cheap", tiers.tiers.cheap.as_str()),
            ("normal", tiers.tiers.normal.as_str()),
            ("powerful", tiers.tiers.powerful.as_str()),
        ],
        models
            .models
            .iter()
            .filter(|model| model.dispatchable)
            .map(|model| (model.id.clone(), model.picker_label())),
        value.model.as_deref(),
    );
    let create = active.controls.on_create_only;
    rsx! {
        DialogFrame {id:"production-precreate-dialog", title:"New agent configuration", class:"loadout-dialog", on_close:move |_|close.call(()),
            p {class:"ui-secondary","Optional overrides apply to this new-agent draft only. Leave the title blank for the existing neutral Agent N name. Create does not send a message; first Send uses this same draft and the sole creator."}
            label {class:"settings-field",r#for:"production-precreate-title","Optional title"
                input {id:"production-precreate-title",class:"ui-input",value:value.title,disabled,oninput:move |event| edit(draft,current,|draft|draft.title=event.value())}
            }
            label {class:"settings-field",r#for:"production-precreate-prompt","Agent instructions"
                textarea {id:"production-precreate-prompt",class:"ui-textarea",value:value.prompt,disabled,oninput:move |event| edit(draft,current,|draft|draft.prompt=event.value())}
            }
            label {class:"settings-field",r#for:"production-precreate-model","Model override"
                select {id:"production-precreate-model",class:"ui-select",value:model,disabled,onchange:move |event| edit(draft,current,|draft|draft.model=(!event.value().is_empty()).then(||event.value())),
                    for (id,label) in choices {option {value:id,"{label}"}}
                }
            }
            label {class:"settings-field",r#for:"production-precreate-effort","Reasoning effort override"
                select {id:"production-precreate-effort",class:"ui-select",value:effort,disabled,onchange:move |event|edit(draft,current,|draft|draft.effort=(!event.value().is_empty()).then(||event.value())),
                    option {value:"","Inherit Canvas default"}
                    for effort in super::super::draft::REASONING_EFFORTS {option {value:effort,"{effort}"}}
                }
            }
            if !valid {p {class:"ui-error",role:"alert","This new-agent target is no longer current. Close and start a new draft."}}
            if let Some(error)=active.controls.error {p {class:"ui-error",role:"alert","{error}"}}
            if pending {p {role:"status","Creating agent…"}}
            div {class:"ui-actions",
                ActionButton {label:"Keep draft and close",disabled:pending,onclick:move |_|close.call(())}
                ActionButton {label:"Reset overrides",disabled:disabled || !dirty,onclick:move |_|edit(draft,current,Draft::reset)}
                ActionButton {label:"Create agent without message",tone:ButtonTone::Primary,disabled:disabled || !draft_valid,busy:pending,onclick:move |_| {
                    if let Some(target)=target.clone().filter(|target|current.peek().accepts(target) && !current.peek().controls.pending) {create.call(target);}
                }}
            }
        }
    }
}

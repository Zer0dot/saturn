use super::super::lifecycle::Target;
use super::Context;
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::{
    surfaces::settings::{Category, LoadState, SettingsData},
    ui::ActionButton,
};

pub(in crate::production::configuration) struct CommunicationGrant {
    id: String,
    allowed: bool,
    failed: bool,
}

fn selected_http(settings: &SettingsData) -> Option<String> {
    if !settings.open || settings.category != Category::Integrations {
        return None;
    }
    let inventory = settings.inventory()?;
    if inventory.state != LoadState::Ready {
        return None;
    }
    let visible = inventory.filtered();
    let shown = visible
        .iter()
        .find(|item| Some(&item.id) == inventory.selected.as_ref())
        .or_else(|| visible.first())?;
    (shown.kind == "http").then(|| shown.id.clone())
}

pub(in crate::production::configuration) fn use_communication_grant(mut context: Context) {
    let selection = use_memo(move || {
        let state = context.state.read();
        selected_http(&state.settings).map(|id| (state.life.session, id))
    });
    use_effect(move || {
        if context.state.peek().communication_grant.is_some() {
            context.state.write().communication_grant = None;
        }
        if let Some((session, id)) = selection() {
            context.load_communication_grant(session, id);
        }
    });
}

impl Context {
    fn communication_grant_selected(self, session: u64, id: &str) -> bool {
        self.in_session(session)
            && selected_http(&self.state.peek().settings).as_deref() == Some(id)
    }

    fn load_communication_grant(mut self, session: u64, id: String) {
        if !self.communication_grant_selected(session, &id) {
            return;
        }
        let target = Target::Integration(id.clone());
        let ticket = {
            let mut state = self.state.write();
            if state.life.busy(&target) {
                return;
            }
            state.life.begin_read(target)
        };
        spawn(async move {
            if !self.valid(&ticket, false) || !self.communication_grant_selected(session, &id) {
                return;
            }
            let allowed = api::fetch_communication_grant(&id).await;
            if self.valid(&ticket, false) && self.communication_grant_selected(session, &id) {
                self.state.write().communication_grant =
                    allowed.map(|allowed| CommunicationGrant {
                        id,
                        allowed,
                        failed: false,
                    });
            }
        });
    }

    fn save_communication_grant(mut self, session: u64, id: String, allow: bool) {
        if !self.communication_grant_selected(session, &id) {
            return;
        }
        let ticket = {
            let mut state = self.state.write();
            if !state
                .communication_grant
                .as_ref()
                .is_some_and(|grant| grant.id == id && !grant.failed && grant.allowed != allow)
            {
                return;
            }
            let Some(ticket) = state.life.begin_write(Target::Integration(id.clone())) else {
                return;
            };
            ticket
        };
        // Keep the write ticket until settlement even if the inspector closes.
        dioxus::core::spawn_forever(async move {
            if !self.before_write(&ticket) {
                return;
            }
            if !self.communication_grant_selected(session, &id) {
                self.state.write().life.finish_write(&ticket, false);
                return;
            }
            let success = api::save_communication_grant(&id, allow).await.is_ok();
            if !self.valid(&ticket, true) {
                return;
            }
            let selected = self.communication_grant_selected(session, &id);
            let mut state = self.state.write();
            state.life.finish_write(&ticket, success);
            if selected {
                state.communication_grant = Some(CommunicationGrant {
                    id,
                    allowed: if success { allow } else { !allow },
                    failed: !success,
                });
            }
        });
    }
}

#[component]
pub(super) fn GrantControl(context: Context, integration_id: String, session: u64) -> Element {
    let state = context.state.read();
    let Some(grant) = state
        .communication_grant
        .as_ref()
        .filter(|grant| grant.id == integration_id)
    else {
        return rsx! {};
    };
    let allowed = grant.allowed;
    let failed = grant.failed;
    let busy = state
        .life
        .busy(&Target::Integration(integration_id.clone()));
    drop(state);
    rsx! {
        div { class: "ui-setting-row",
            span { "Allow plain-text messages to any destination" }
            span { class: "settings-badge", role: "status",
                if failed { "Unknown" } else if allowed { "On" } else { "Off" }
            }
        }
        p { class: "ui-secondary", "Off by default. Only attached agents can use this permission. Sensitive content is still checked." }
        if failed {
            p { class: "ui-error", role: "alert", "Could not update communication permission." }
            ActionButton { label: "Refresh communication permission", disabled: busy,
                onclick: move |_| context.load_communication_grant(session, integration_id.clone()) }
        } else {
            ActionButton { label: if allowed { "Revoke permission" } else { "Allow any destination" }, busy,
                onclick: move |_| context.save_communication_grant(session, integration_id.clone(), !allowed) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::production::configuration::data::ConfigurationState;
    use saturn_app_client::surfaces::settings::InventoryItem;

    fn integration(id: &str, kind: &str) -> InventoryItem {
        InventoryItem {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            kind: kind.into(),
            status: String::new(),
            origin: String::new(),
            agents: Vec::new(),
            details: Vec::new(),
            instructions: None,
            files: Vec::new(),
            editor: None,
            modification_route: String::new(),
        }
    }

    fn settings() -> SettingsData {
        let mut settings = ConfigurationState::default().settings;
        settings.open = true;
        settings.category = Category::Integrations;
        let inventory = settings.inventory_mut().unwrap();
        inventory.state = LoadState::Ready;
        inventory.items = vec![
            integration("first", "http"),
            integration("second", "http"),
            integration("watcher", "watcher"),
        ];
        settings
    }

    #[test]
    fn grant_follows_the_visible_integration_not_the_filtered_out_selection() {
        let mut settings = settings();
        assert_eq!(selected_http(&settings).as_deref(), Some("first"));

        settings.inventory_mut().unwrap().selected = Some("second".into());
        assert_eq!(selected_http(&settings).as_deref(), Some("second"));

        settings.inventory_mut().unwrap().query = "first".into();
        assert_eq!(selected_http(&settings).as_deref(), Some("first"));

        settings.inventory_mut().unwrap().query = "watcher".into();
        assert!(selected_http(&settings).is_none());
    }

    #[test]
    fn grant_has_no_target_outside_open_ready_integration_details() {
        let mut settings = settings();
        settings.open = false;
        assert!(selected_http(&settings).is_none());
        settings.open = true;
        settings.category = Category::Skills;
        assert!(selected_http(&settings).is_none());
        settings.category = Category::Integrations;
        settings.inventory_mut().unwrap().state = LoadState::Loading;
        assert!(selected_http(&settings).is_none());
    }
}

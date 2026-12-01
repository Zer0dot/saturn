use dioxus::prelude::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Surface {
    #[default]
    Foundation,
    Shell,
    Conversation,
    Settings,
    Providers,
    Loadout,
    Composed,
}

impl Surface {
    // Register each lane only once its implementation has been integrated.
    pub fn available() -> &'static [Self] {
        &[
            Self::Foundation,
            Self::Shell,
            Self::Conversation,
            Self::Settings,
            Self::Providers,
            Self::Loadout,
            Self::Composed,
        ]
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Foundation => "foundation",
            Self::Shell => "shell",
            Self::Conversation => "conversation",
            Self::Settings => "settings",
            Self::Providers => "providers",
            Self::Loadout => "loadout",
            Self::Composed => "composed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Foundation => "Foundation",
            Self::Shell => "Shell",
            Self::Conversation => "Conversation",
            Self::Settings => "Settings",
            Self::Providers => "Provider models",
            Self::Loadout => "Loadout",
            Self::Composed => "Composed app",
        }
    }

    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("shell") => Self::Shell,
            Some("conversation") => Self::Conversation,
            Some("settings") => Self::Settings,
            Some("providers") => Self::Providers,
            Some("loadout") => Self::Loadout,
            Some("composed") => Self::Composed,
            _ => Self::Foundation,
        }
    }

    fn registered(self) -> Self {
        if Self::available().contains(&self) {
            self
        } else {
            Self::Foundation
        }
    }

    pub fn requested() -> Self {
        let query = web_sys::window()
            .and_then(|window| window.location().search().ok())
            .and_then(|search| web_sys::UrlSearchParams::new_with_str(&search).ok())
            .and_then(|params| params.get("surface"));
        Self::parse(query.as_deref()).registered()
    }

    pub fn render(self) -> Element {
        match self.registered() {
            Self::Foundation => rsx! { super::FoundationPilot {} },
            Self::Shell => rsx! { saturn_app_client::surfaces::shell::preview::ShellPreview {} },
            Self::Conversation => {
                rsx! { saturn_app_client::surfaces::conversation::preview::ConversationPreview {} }
            }
            Self::Loadout => {
                rsx! { saturn_app_client::surfaces::loadout::preview::LoadoutPreview {} }
            }
            Self::Settings => rsx! { super::composed::SettingsWithEditor {} },
            Self::Providers => rsx! {
                document::Stylesheet { href: asset!("/assets/ui-settings.css") }
                div { class: "saturn-ui",
                    saturn_app_client::surfaces::settings::providers::preview::ProviderModelsPreview {}
                }
            },
            Self::Composed => rsx! { super::composed::ComposedPreview {} },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Surface;

    #[test]
    fn route_names_are_explicit_and_unknown_names_stay_in_foundation() {
        for surface in [
            Surface::Foundation,
            Surface::Shell,
            Surface::Conversation,
            Surface::Settings,
            Surface::Providers,
            Surface::Loadout,
            Surface::Composed,
        ] {
            assert_eq!(Surface::parse(Some(surface.key())), surface);
        }
        assert_eq!(Surface::parse(None), Surface::Foundation);
        assert_eq!(Surface::parse(Some("/api/v1/events")), Surface::Foundation);
        assert_eq!(Surface::parse(Some("Shell")), Surface::Foundation);
    }

    #[test]
    fn only_registered_views_can_be_selected() {
        for surface in [
            Surface::Foundation,
            Surface::Shell,
            Surface::Conversation,
            Surface::Settings,
            Surface::Providers,
            Surface::Loadout,
            Surface::Composed,
        ] {
            assert!(Surface::available().contains(&surface.registered()));
        }
    }
}

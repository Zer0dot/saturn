use super::*;

#[test]
fn settings_has_exact_confirmed_categories_and_controls_only_search() {
    assert_eq!(Category::ALL.len(), 14);
    assert_eq!(
        Category::ALL
            .iter()
            .filter(|category| category.personal())
            .count(),
        3
    );
    assert_eq!(search_controls("tokens")[0].category, Category::Models);
    assert_eq!(search_controls("private-host")[0].id, "hosts");
    assert!(search_controls("example skill").is_empty());
    assert!(search_controls("   ").is_empty());
    assert!(search_controls("EXA")
        .iter()
        .all(|result| result.category == Category::Connections));
    assert!(CONTROLS.iter().all(|control| !control.category.inventory()));
}

#[test]
fn staged_forms_compare_actual_saved_values_and_do_not_commit_noops() {
    let mut draft = FormDraft::new(&[("text", "saved")]);
    draft.commit();
    assert!(draft.state == crate::ui::EditorState::Ready);
    draft.edit("text".into(), "changed".into());
    assert!(draft.dirty());
    draft.state = crate::ui::EditorState::Conflict;
    draft.edit("text".into(), "saved".into());
    assert!(!draft.dirty());
    assert!(draft.state == crate::ui::EditorState::Ready);
}

#[test]
fn pending_form_cannot_reset_or_edit_its_submitted_values() {
    let mut draft = FormDraft::new(&[("text", "saved")]);
    draft.edit("text".into(), "submitted".into());
    draft.state = crate::ui::EditorState::Saving;
    draft.reset();
    draft.edit("text".into(), "replacement".into());
    assert_eq!(draft.value("text"), "submitted");
    assert_eq!(draft.saved.get("text").unwrap(), "saved");
    assert!(draft.state.is_busy());
}

#[cfg(feature = "ui-gallery")]
mod fixture {
    use super::*;
    use crate::surfaces::{EditorKind, EditorRequest};
    use crate::ui::{EditorState, FeedbackState};
    use preview::{SaveOutcome, SettingsFixture};

    fn edit(fixture: &mut SettingsFixture, id: FormId, key: &str, value: &str) {
        fixture.dispatch(SettingsIntent::Edit(id, key.into(), value.into()));
    }

    #[test]
    fn navigation_keeps_each_draft_and_apply_only_commits_its_editor() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Open);
        edit(&mut fixture, FormId::Instructions, "text", "draft guidance");
        fixture.dispatch(SettingsIntent::Navigate(Category::Account));
        edit(&mut fixture, FormId::Account, "name", "New name");
        fixture.dispatch(SettingsIntent::Apply(FormId::Account));
        assert!(!fixture.data.form(FormId::Account).dirty());
        assert!(fixture.data.form(FormId::Instructions).dirty());
        fixture.dispatch(SettingsIntent::Close);
        assert!(fixture.data.open && fixture.data.close_guard);
        fixture.dispatch(SettingsIntent::Reset(FormId::Instructions));
        assert!(!fixture.data.close_guard);
        fixture.dispatch(SettingsIntent::Close);
        assert!(!fixture.data.open);
        fixture.dispatch(SettingsIntent::Open);
        assert_eq!(fixture.data.category, Category::General);
    }

    #[test]
    fn clean_revert_clears_guard_and_next_draft_does_not_inherit_warning() {
        let mut fixture = SettingsFixture::default();
        let original = fixture.data.form(FormId::Instructions).value("text");
        edit(&mut fixture, FormId::Instructions, "text", "dirty");
        fixture.dispatch(SettingsIntent::Close);
        edit(&mut fixture, FormId::Instructions, "text", &original);
        assert!(!fixture.data.close_guard);
        edit(&mut fixture, FormId::Instructions, "text", "new draft");
        assert!(!fixture.data.close_guard);
    }

    #[test]
    fn save_failure_conflict_loading_and_retry_never_erase_drafts() {
        let mut fixture = SettingsFixture::default();
        edit(&mut fixture, FormId::Instructions, "text", "keep this");
        for outcome in [
            SaveOutcome::Failure,
            SaveOutcome::Conflict,
            SaveOutcome::Saving,
        ] {
            fixture.dispatch(SettingsIntent::Reset(FormId::Instructions));
            edit(&mut fixture, FormId::Instructions, "text", "keep this");
            fixture.outcome = outcome;
            fixture.dispatch(SettingsIntent::Apply(FormId::Instructions));
            assert_eq!(
                fixture.data.form(FormId::Instructions).value("text"),
                "keep this"
            );
            assert!(fixture.data.form(FormId::Instructions).dirty());
        }
        assert!(fixture.data.form(FormId::Instructions).state == EditorState::Saving);
        fixture.complete_save();
        assert!(!fixture.data.form(FormId::Instructions).dirty());
        fixture.set_state("failure");
        assert!(matches!(fixture.data.load, LoadState::Failed(_)));
        fixture.dispatch(SettingsIntent::RetryLoad);
        assert_eq!(
            fixture.data.form(FormId::Instructions).value("text"),
            "keep this"
        );
    }

    fn pending_instruction_save() -> SettingsFixture {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Open);
        edit(
            &mut fixture,
            FormId::Instructions,
            "text",
            "submitted guidance",
        );
        fixture.outcome = SaveOutcome::Saving;
        fixture.dispatch(SettingsIntent::Apply(FormId::Instructions));
        fixture.dispatch(SettingsIntent::Close);
        fixture
    }

    #[test]
    fn pending_save_rejects_discard_and_target_resets_but_not_independent_forms() {
        let mut fixture = pending_instruction_save();
        let forms = fixture.data.forms.clone();
        for intent in [
            SettingsIntent::DiscardAndClose,
            SettingsIntent::Reset(FormId::Instructions),
            SettingsIntent::Reload(FormId::Instructions),
        ] {
            fixture.dispatch(intent);
            assert!(fixture.data.open && fixture.data.close_guard);
            assert!(fixture.data.saving());
            assert!(fixture.data.forms == forms);
        }
        for reset in [
            SettingsIntent::Reset(FormId::Account),
            SettingsIntent::Reload(FormId::Account),
        ] {
            edit(&mut fixture, FormId::Account, "name", "other draft");
            fixture.dispatch(reset);
            assert!(!fixture.data.form(FormId::Account).dirty());
        }
        edit(&mut fixture, FormId::Model, "budget", "48000");
        fixture.dispatch(SettingsIntent::ResetContextOverrides);
        assert_eq!(fixture.data.form(FormId::Model).value("budget"), "");
        fixture.dispatch(SettingsIntent::Reset(FormId::Model));
        edit(&mut fixture, FormId::Account, "name", "independent save");
        fixture.outcome = SaveOutcome::Success;
        fixture.dispatch(SettingsIntent::Apply(FormId::Account));
        assert!(!fixture.data.form(FormId::Account).dirty());
        assert_eq!(
            fixture.data.form(FormId::Account).value("name"),
            "independent save"
        );
        assert!(fixture.data.form(FormId::Instructions) == forms[&FormId::Instructions]);
        assert!(fixture.data.open && fixture.data.close_guard);
    }

    #[test]
    fn pending_model_context_cannot_be_reset_to_inherit() {
        let mut fixture = SettingsFixture::default();
        edit(&mut fixture, FormId::Model, "budget", "48000");
        fixture.outcome = SaveOutcome::Saving;
        fixture.dispatch(SettingsIntent::Apply(FormId::Model));
        let submitted = fixture.data.form(FormId::Model);
        assert!(submitted.state.is_busy());
        fixture.dispatch(SettingsIntent::ResetContextOverrides);
        assert!(fixture.data.form(FormId::Model) == submitted);
    }

    #[test]
    fn successful_pending_save_clears_only_a_clean_guard_and_failure_keeps_draft() {
        let mut fixture = pending_instruction_save();
        fixture.complete_save();
        assert!(!fixture.data.saving());
        assert!(!fixture.data.close_guard);
        assert!(fixture.data.open);
        assert_eq!(
            fixture.data.form(FormId::Instructions).value("text"),
            "submitted guidance"
        );
        assert!(!fixture.data.form(FormId::Instructions).dirty());
        fixture.dispatch(SettingsIntent::Close);
        assert!(!fixture.data.open);

        let mut fixture = pending_instruction_save();
        edit(&mut fixture, FormId::Account, "name", "other draft");
        fixture.complete_save();
        assert!(fixture.data.close_guard);
        assert!(!fixture.data.form(FormId::Instructions).dirty());
        assert!(fixture.data.form(FormId::Account).dirty());

        let mut fixture = pending_instruction_save();
        let saved = fixture.data.form(FormId::Instructions).saved;
        fixture.fail_save();
        assert!(fixture.data.open && fixture.data.close_guard);
        assert!(!fixture.data.saving());
        let draft = fixture.data.form(FormId::Instructions);
        assert_eq!(draft.value("text"), "submitted guidance");
        assert!(draft.saved == saved && draft.dirty());
        assert!(matches!(draft.state, EditorState::Failed(_)));
        fixture.dispatch(SettingsIntent::DiscardAndClose);
        assert!(!fixture.data.open && !fixture.data.close_guard);
        assert!(!fixture.data.dirty());
    }

    #[test]
    fn rejected_busy_discard_preserves_pending_shared_editor_close_intent() {
        let mut fixture = pending_instruction_save();
        let request = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "example-skill".into(),
            agent_id: None,
        };
        fixture.open_editor(request.clone());
        fixture.dispatch(SettingsIntent::DiscardAndClose);
        assert_eq!(fixture.editor_request.as_ref(), Some(&request));
        assert!(fixture.take_ready_editor_request().is_none());
        assert!(fixture.data.open && fixture.data.close_guard);
        fixture.fail_save();
        assert_eq!(fixture.editor_request.as_ref(), Some(&request));
        fixture.dispatch(SettingsIntent::DiscardAndClose);
        assert_eq!(fixture.take_ready_editor_request(), Some(request));
        assert!(fixture.take_ready_editor_request().is_none());
    }

    #[test]
    fn pending_save_disables_discard_and_only_the_pending_editor_controls() {
        use dioxus::prelude::*;
        fn root(data: SettingsData) -> Element {
            rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {} } }
        }
        fn render(data: SettingsData) -> String {
            let mut dom = VirtualDom::new_with_props(root, data);
            dom.rebuild_in_place();
            dioxus_ssr::render(&dom)
        }
        fn button_attributes<'a>(html: &'a str, label: &str) -> &'a str {
            html.split_once(label)
                .unwrap()
                .0
                .rsplit_once("<button")
                .unwrap()
                .1
        }
        let mut fixture = pending_instruction_save();
        fixture.data.category = Category::Instructions;
        let html = render(fixture.data.clone());
        assert!(button_attributes(&html, "Discard &#38; close").contains("disabled"));
        assert!(button_attributes(&html, ">Reset</button>").contains("disabled"));
        assert!(html
            .split_once("<textarea")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0
            .contains("disabled"));

        edit(&mut fixture, FormId::Account, "name", "other draft");
        fixture.data.category = Category::Account;
        let html = render(fixture.data);
        assert!(button_attributes(&html, "Discard &#38; close").contains("disabled"));
        assert!(!button_attributes(&html, ">Reset</button>").contains("disabled"));
        assert!(!button_attributes(&html, ">Apply</button>").contains("disabled"));

        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Open);
        edit(&mut fixture, FormId::Account, "name", "submitted name");
        edit(&mut fixture, FormId::Instructions, "text", "other draft");
        fixture.outcome = SaveOutcome::Saving;
        fixture.dispatch(SettingsIntent::Apply(FormId::Account));
        fixture.dispatch(SettingsIntent::Close);
        fixture.data.category = Category::Instructions;
        let html = render(fixture.data);
        assert!(!html.contains("<fieldset"));
        assert!(!button_attributes(&html, ">Reset</button>").contains("disabled"));
        assert!(!button_attributes(&html, ">Apply</button>").contains("disabled"));
        assert!(!html
            .split_once("<textarea")
            .unwrap()
            .1
            .split_once('>')
            .unwrap()
            .0
            .contains("disabled"));
        assert!(button_attributes(&html, "Discard &#38; close").contains("disabled"));
    }

    #[test]
    fn member_retains_personal_edits_but_cannot_mutate_shared_configuration() {
        let mut fixture = SettingsFixture::default();
        fixture.data.role = Role::Member;
        edit(&mut fixture, FormId::Instructions, "text", "not allowed");
        assert!(!fixture.data.form(FormId::Instructions).dirty());
        fixture.dispatch(SettingsIntent::Pause(true));
        assert!(!fixture.data.paused);
        edit(&mut fixture, FormId::Account, "name", "Member name");
        fixture.dispatch(SettingsIntent::Apply(FormId::Account));
        assert_eq!(
            fixture.data.form(FormId::Account).value("name"),
            "Member name"
        );
        fixture.open_editor(EditorRequest {
            kind: EditorKind::Skill,
            item_id: "example-skill".into(),
            agent_id: None,
        });
        assert!(fixture.editor_request.is_some());
    }

    #[test]
    fn shared_editor_handoff_waits_for_dirty_close_and_is_consumed_once() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Open);
        edit(&mut fixture, FormId::Instructions, "text", "unsaved");
        let request = EditorRequest {
            kind: EditorKind::Skill,
            item_id: "example-skill".into(),
            agent_id: None,
        };
        fixture.open_editor(request.clone());
        assert!(fixture.take_ready_editor_request().is_none());
        assert!(fixture.data.close_guard);
        fixture.dispatch(SettingsIntent::DiscardAndClose);
        assert_eq!(fixture.take_ready_editor_request(), Some(request));
        assert!(fixture.take_ready_editor_request().is_none());
    }

    #[test]
    fn failed_immediate_save_retains_value_and_saving_is_not_success() {
        let mut fixture = SettingsFixture::default();
        fixture.outcome = SaveOutcome::Failure;
        fixture.dispatch(SettingsIntent::ReduceMotion(true));
        assert!(!fixture.data.reduce_motion);
        assert!(matches!(fixture.data.feedback, FeedbackState::Error(_)));
        fixture.outcome = SaveOutcome::Saving;
        fixture.dispatch(SettingsIntent::Pause(true));
        assert!(!fixture.data.paused);
        assert!(fixture.data.feedback == FeedbackState::Saving);
        fixture.complete_save();
        assert!(fixture.data.paused);
    }

    #[test]
    fn conflict_reassignment_is_explicit_and_cancel_preserves_both_bindings() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Shortcut("sidebar".into(), "M".into()));
        assert!(fixture.data.shortcut_conflict.is_some());
        assert_eq!(fixture.data.shortcuts[1].binding, "N");
        fixture.dispatch(SettingsIntent::CancelShortcut);
        assert_eq!(fixture.data.shortcuts[2].binding, "M");
        fixture.dispatch(SettingsIntent::Shortcut("sidebar".into(), "M".into()));
        fixture.dispatch(SettingsIntent::ReassignShortcut);
        assert_eq!(fixture.data.shortcuts[1].binding, "M");
        assert!(fixture.data.shortcuts[2].binding.is_empty());
        fixture.dispatch(SettingsIntent::Shortcut(
            "sidebar".into(),
            "Ctrl/⌘+T".into(),
        ));
        assert_eq!(fixture.data.shortcuts[1].binding, "M");
    }

    #[test]
    fn tier_names_and_fallbacks_validate_without_destroying_draft() {
        let mut fixture = SettingsFixture::default();
        edit(&mut fixture, FormId::Tier, "name", "CHEAP");
        fixture.dispatch(SettingsIntent::Apply(FormId::Tier));
        assert!(matches!(
            fixture.data.form(FormId::Tier).state,
            EditorState::Failed(_)
        ));
        fixture.dispatch(SettingsIntent::Reset(FormId::Tier));
        edit(&mut fixture, FormId::Tier, "fallback", "Choose tier");
        edit(&mut fixture, FormId::Tier, "fallback-tier", "normal");
        fixture.dispatch(SettingsIntent::Apply(FormId::Tier));
        assert!(matches!(
            fixture.data.form(FormId::Tier).state,
            EditorState::Failed(_)
        ));
    }

    #[test]
    fn context_reset_inherits_and_advanced_options_cannot_shadow_credentials() {
        let mut fixture = SettingsFixture::default();
        edit(&mut fixture, FormId::Model, "budget", "40000");
        fixture.dispatch(SettingsIntent::Apply(FormId::Model));
        fixture.dispatch(SettingsIntent::ResetContextOverrides);
        assert!(fixture.data.form(FormId::Model).value("budget").is_empty());
        assert!(fixture.data.form(FormId::Model).dirty());
        edit(
            &mut fixture,
            FormId::Model,
            "options",
            r#"{"api_key":"not-a-secret"}"#,
        );
        fixture.dispatch(SettingsIntent::Apply(FormId::Model));
        assert!(matches!(
            fixture.data.form(FormId::Model).state,
            EditorState::Failed(_)
        ));
    }

    #[test]
    fn reported_limit_and_failed_authentication_are_not_overridden() {
        let mut fixture = SettingsFixture::default();
        fixture.set_state("known-limit");
        edit(&mut fixture, FormId::Model, "budget", "64001");
        fixture.dispatch(SettingsIntent::Apply(FormId::Model));
        assert!(matches!(
            fixture.data.form(FormId::Model).state,
            EditorState::Failed(_)
        ));
        fixture.data.providers[0].authentication = "Failed".into();
        edit(
            &mut fixture,
            FormId::Provider,
            "replacement",
            "Apply unverified · auth check unsupported",
        );
        fixture.dispatch(SettingsIntent::Apply(FormId::Provider));
        assert!(matches!(
            fixture.data.form(FormId::Provider).state,
            EditorState::Failed(_)
        ));
        assert!(fixture.data.form(FormId::Provider).dirty());
    }

    #[test]
    fn invalid_archive_and_failed_bulk_actions_show_errors_in_active_confirmation() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Danger(DangerKind::StopAll));
        fixture.dispatch(SettingsIntent::Acknowledge(true));
        fixture.outcome = SaveOutcome::Failure;
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(!fixture.data.paused);
        assert!(fixture.data.confirmation.as_ref().unwrap().error.is_some());
        fixture.outcome = SaveOutcome::Success;
        fixture.dispatch(SettingsIntent::CancelDanger);
        fixture.archive_result = "invalid".into();
        fixture.dispatch(SettingsIntent::Danger(DangerKind::RestoreCanvas));
        fixture.dispatch(SettingsIntent::ChooseArchive);
        fixture.dispatch(SettingsIntent::ValidateArchive);
        assert!(fixture.data.confirmation.as_ref().unwrap().error.is_some());
    }

    #[test]
    fn last_admin_cannot_be_revoked_or_demoted_and_identity_is_retained() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::UserRole(
            "fixture-user".into(),
            Role::Member,
        ));
        fixture.dispatch(SettingsIntent::RevokeUser("fixture-user".into()));
        assert_eq!(fixture.data.users[0].role, Role::Admin);
        assert_eq!(fixture.data.users[0].status, "Active");
        fixture.dispatch(SettingsIntent::UserRole(
            "fixture-member".into(),
            Role::Admin,
        ));
        assert!(!fixture.data.users[0].last_admin);
        fixture.dispatch(SettingsIntent::RevokeUser("fixture-user".into()));
        assert_eq!(fixture.data.users[0].id, "fixture-user");
        assert!(fixture.data.users[0].status.starts_with("Access revoked"));
        assert!(fixture.data.users[1].last_admin);
    }

    #[test]
    fn inventory_preserves_unattached_definitions_and_webhooks_have_no_editor() {
        let fixture = SettingsFixture::default();
        let mut inventory = fixture.data.inventories[0].clone();
        assert_eq!(inventory.items.len(), 5);
        inventory.association = "unattached".into();
        let filtered = inventory.filtered();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].kind, "Watcher");
        assert!(filtered[0]
            .details
            .iter()
            .any(|(_, value)| value == "No delivery target"));
        assert!(inventory
            .items
            .iter()
            .find(|item| item.kind == "Webhook")
            .unwrap()
            .editor
            .is_none());
        assert_eq!(fixture.data.inventories[2].state, LoadState::Unavailable);
    }

    #[test]
    fn stop_clear_and_restore_have_distinct_effects_with_confirmations() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Danger(DangerKind::StopAll));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(!fixture.data.paused);
        fixture.dispatch(SettingsIntent::Acknowledge(true));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(fixture.data.paused);
        fixture.dispatch(SettingsIntent::Pause(false));
        fixture.dispatch(SettingsIntent::Danger(DangerKind::ClearPending));
        fixture.dispatch(SettingsIntent::Acknowledge(true));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(!fixture.data.paused);
        fixture.archive_result = "invalid".into();
        fixture.dispatch(SettingsIntent::Danger(DangerKind::RestoreCanvas));
        fixture.dispatch(SettingsIntent::ChooseArchive);
        fixture.dispatch(SettingsIntent::ValidateArchive);
        fixture.dispatch(SettingsIntent::Acknowledge(true));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(!fixture.data.paused);
        fixture.archive_result = "reconnect".into();
        fixture.dispatch(SettingsIntent::ChooseArchive);
        fixture.dispatch(SettingsIntent::ValidateArchive);
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert!(fixture.data.paused);
        assert_eq!(fixture.data.providers[0].status, "Needs reconnection");
    }

    #[test]
    fn removing_in_use_tier_requires_replacement_and_migrates_local_references() {
        let mut fixture = SettingsFixture::default();
        fixture.dispatch(SettingsIntent::Danger(DangerKind::DeleteTier));
        fixture.dispatch(SettingsIntent::Acknowledge(true));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert_eq!(fixture.data.tiers.len(), 3);
        fixture.dispatch(SettingsIntent::Replacement("cheap".into()));
        fixture.dispatch(SettingsIntent::ConfirmDanger);
        assert_eq!(fixture.data.tiers.len(), 2);
        assert_eq!(fixture.data.form(FormId::Tier).value("default"), "cheap");
        assert_eq!(fixture.data.form(FormId::Tier).value("id"), "cheap");
    }

    #[test]
    fn every_category_renders_for_both_roles_without_runtime_context() {
        use dioxus::prelude::*;
        fn root(data: SettingsData) -> Element {
            rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {} } }
        }
        for role in [Role::Admin, Role::Member] {
            for category in Category::ALL {
                let mut fixture = SettingsFixture::default();
                fixture.data.open = true;
                fixture.data.role = role;
                fixture.data.category = category;
                let mut dom = VirtualDom::new_with_props(root, fixture.data);
                dom.rebuild_in_place();
                let html = dioxus_ssr::render(&dom);
                let heading = html
                    .split_once("<h2>")
                    .and_then(|(_, tail)| tail.split_once("</h2>"))
                    .map(|(heading, _)| heading);
                let expected = category.label().replace('&', "&#38;");
                assert_eq!(
                    heading,
                    Some(expected.as_str()),
                    "{} heading: {html}",
                    category.label()
                );
                assert!(!html.contains("type=\"password\""));
                if category == Category::General {
                    assert!(!html.contains("Follows system preference"));
                    assert!(!html.contains(">Reduced<"));
                    assert!(html.contains("Permission not requested"));
                }
            }
        }
    }

    #[test]
    fn complete_metadata_and_private_fields_are_distinct_from_secret_values() {
        let mut dom = dioxus::prelude::VirtualDom::new(|| {
            use dioxus::prelude::*;
            let mut fixture = SettingsFixture::default();
            fixture.data.category = Category::Skills;
            fixture.data.inventories[1].selected = Some("example-skill".into());
            fixture.data.open = true;
            rsx! { SettingsView { data: fixture.data, on_intent: |_| {}, on_editor_request: |_| {} } }
        });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("Open shared skill editor"));
        assert!(html.contains("reference.md"));
        assert!(!html.contains("who attached"));
        assert!(!html.contains("type=\"password\""));
    }
}

#[test]
fn capability_search_never_routes_to_unavailable_controls() {
    let capabilities = SettingsCapabilities {
        categories: Some(vec![
            Category::Account,
            Category::Models,
            Category::Instructions,
        ]),
        forms: Some(vec![FormId::Account, FormId::Tier, FormId::Instructions]),
        tier_fallback: false,
        ..Default::default()
    };
    assert!(capabilities.search("private-host").is_empty());
    assert!(capabilities.search("tokens").is_empty());
    assert!(capabilities.search("fallback").is_empty());
    assert_eq!(capabilities.search("effort")[0].id, "tier");
    assert!(SettingsCapabilities::default().allows(Category::Runtime));
    assert!(SettingsCapabilities::default().allows_form(FormId::Provider));
}

#[cfg(feature = "ui-gallery")]
#[test]
fn restricted_settings_omit_unsupported_forms_fields_and_categories() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let mut data = preview::SettingsFixture::default().data;
        data.open = true;
        data.category = Category::Models;
        rsx! { SettingsView {
            data, on_intent: |_| {}, on_editor_request: |_| {},
            capabilities: SettingsCapabilities {
                categories: Some(vec![Category::Account, Category::Models, Category::Instructions]),
                forms: Some(vec![FormId::Account, FormId::Tier, FormId::Instructions]),
                inventory_create: false, inventory_associations: false, role_badge: false, account_auth_actions: false,
                tier_metadata: false, tier_fallback: false, controls: None,
            }
        } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Model configuration"));
    assert!(html.contains("Canvas default tier"));
    for unavailable in [
        "Provider connections",
        "Connection settings",
        "Add tier",
        "Delete tier…",
        "Reusable model configuration",
        "Canvas default fallback",
        "Tier fallback",
        "settings-tier-name",
        "Users &amp; access",
        "Runtime &amp; data",
    ] {
        assert!(
            !html.contains(unavailable),
            "unexpected unsupported control: {unavailable}"
        );
    }
}

#[cfg(feature = "ui-gallery")]
#[test]
fn restricted_account_has_real_profile_controls_not_fake_auth_links() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let mut data = preview::SettingsFixture::default().data;
        data.open = true;
        data.category = Category::Account;
        rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {},
        capabilities: SettingsCapabilities { account_auth_actions: false, ..Default::default() } } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Display name"));
    assert!(html.contains("Sign out"));
    assert!(!html.contains("Change password"));
    assert!(!html.contains("Link sign-in method"));
}

#[cfg(feature = "ui-gallery")]
#[test]
fn unknown_inventory_membership_is_not_rendered_as_unattached_or_filtered() {
    use super::preview::SettingsFixture;
    use dioxus::prelude::*;
    fn root(selected: bool) -> Element {
        let mut data = SettingsFixture::default().data;
        data.open = true;
        data.category = Category::Skills;
        let inventory = data
            .inventories
            .iter_mut()
            .find(|i| i.category == Category::Skills)
            .unwrap();
        inventory.association = "not-a-known-agent".into();
        inventory.selected = selected.then(|| inventory.items[0].id.clone());
        rsx! { SettingsView {data, capabilities: SettingsCapabilities {inventory_associations:false, ..Default::default()}, on_intent:move |_|{}, on_editor_request:move |_|{}} }
    }
    for selected in [false, true] {
        let mut dom = VirtualDom::new_with_props(root, selected);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(!html.contains("Unattached") && !html.contains("agent(s)"));
        assert!(!html.contains("<dt>Agents</dt>"));
        assert!(!html.contains("No matching definitions"));
        assert!(!html.contains("settings-filter\">Agent"));
    }
}

#[cfg(feature = "ui-gallery")]
#[test]
fn inspector_heading_without_actions_keeps_the_bare_badge() {
    use super::preview::SettingsFixture;
    use dioxus::prelude::*;
    fn root() -> Element {
        let mut data = SettingsFixture::default().data;
        data.open = true;
        data.category = Category::Skills;
        let inventory = data
            .inventories
            .iter_mut()
            .find(|i| i.category == Category::Skills)
            .unwrap();
        inventory.selected = Some(inventory.items[0].id.clone());
        rsx! { SettingsView {data, capabilities: SettingsCapabilities::default(), on_intent:move |_|{}, on_editor_request:move |_|{}} }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(
        html.contains("</h3><span class=\"settings-badge\">"),
        "{html}"
    );
    assert!(!html.contains("settings-card-actions"));
}

#[test]
fn production_search_only_exposes_supplied_live_controls() {
    let capabilities = SettingsCapabilities {
        controls: Some(vec![ControlDestination {
            category: Category::General,
            id: "display",
            label: "Conversation display",
            keywords: "font history batch",
        }]),
        ..Default::default()
    };
    assert_eq!(capabilities.search("font")[0].id, "display");
    for unavailable in ["password", "retention", "alerts", "invite", "appearance"] {
        assert!(capabilities.search(unavailable).is_empty());
    }
}

#[cfg(feature = "ui-gallery")]
#[test]
fn controlled_category_slot_replaces_fixture_controls_without_replacing_shell() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let data = SettingsData {
            open: true,
            category: Category::General,
            ..preview::SettingsFixture::default().data
        };
        rsx! { SettingsView {
            data, on_intent: |_| {}, on_editor_request: |_| {},
            category_content: Some(rsx! { section { id: "live-preferences", "Actual browser preferences" } }),
        } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Actual browser preferences"));
    assert!(html.contains("Search settings controls"));
    assert!(!html.contains("Needs you desktop alerts"));
    assert!(!html.contains("Follow system"));
}

#[cfg(feature = "ui-gallery")]
#[test]
fn files_and_agents_are_real_searchable_capability_filtered_sections() {
    for (query, category, id) in [
        ("download", Category::Files, "files"),
        ("restore", Category::Agents, "agent-management"),
    ] {
        let results = SettingsCapabilities::default().search(query);
        assert!(results
            .iter()
            .any(|result| result.category == category && result.id == id));
        assert!(SettingsCapabilities {
            categories: Some(vec![Category::General]),
            ..Default::default()
        }
        .search(query)
        .is_empty());
    }
    fn root() -> dioxus::prelude::Element {
        use dioxus::prelude::*;
        let mut data = super::preview::SettingsFixture::default().data;
        data.open = true;
        data.category = Category::Files;
        rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {}, category_content: rsx! { section { id:"settings-files", "Live inventory" } } } }
    }
    let mut dom = dioxus::prelude::VirtualDom::new(root);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Live inventory"));
    assert!(html.contains("settings-files"));
}

#[cfg(feature = "ui-gallery")]
#[test]
fn list_categories_use_list_inspector_and_rail_has_no_select() {
    use super::preview::SettingsFixture;
    use dioxus::prelude::*;
    fn root(category: Category) -> Element {
        let mut data = SettingsFixture::default().data;
        data.open = true;
        data.category = category;
        rsx! { SettingsView {data, capabilities: SettingsCapabilities::default(), on_intent:move |_|{}, on_editor_request:move |_|{}} }
    }
    for category in [Category::Skills, Category::Users] {
        let mut dom = VirtualDom::new_with_props(root, category);
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("settings-category-strip"));
        assert!(!html.contains("<select id=\"settings-category\""));
        assert!(html.contains("class=\"settings-split\""), "{category:?}");
        assert!(html.contains("settings-split-toolbar"));
        assert_eq!(
            html.matches("aria-selected=\"true\"").count(),
            1,
            "{category:?} first row auto-selected"
        );
        assert!(!html.contains("All items"));
        assert!(!html.contains("definitions · Read only"));
    }
    let mut dom = VirtualDom::new_with_props(root, Category::General);
    dom.rebuild_in_place();
    assert!(
        !dioxus_ssr::render(&dom).contains("class=\"settings-split\""),
        "simple categories stay single column"
    );
}

#[cfg(feature = "ui-gallery")]
#[test]
fn tool_approval_header_keeps_refresh_available_when_settings_fail() {
    use dioxus::prelude::*;
    fn root() -> Element {
        let mut data = super::preview::SettingsFixture::default().data;
        data.open = true;
        data.category = Category::ToolApproval;
        data.load = LoadState::Ready;
        data.tool_approval = tool_approval::ToolApprovalData {
            error: Some("Could not load tool approval settings".into()),
            ..Default::default()
        };
        rsx! { SettingsView { data, on_intent: |_| {}, on_editor_request: |_| {} } }
    }
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    let page = dioxus_ssr::render(&dom);
    let (head, body) = page
        .split_once("data-category=\"tool-approval\"")
        .unwrap()
        .1
        .split_once("</header>")
        .unwrap();
    assert!(head.contains("aria-label=\"Refresh tool approval\""));
    assert!(head.contains(">Refresh</button>"));
    assert!(!body.contains("aria-label=\"Refresh tool approval\""));
    assert!(body.contains("role=\"alert\">Could not load tool approval settings"));
}

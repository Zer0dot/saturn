use super::*;
use crate::surfaces::{EditorKind, EditorRequest};
use crate::ui::EditorState;
use dioxus::prelude::*;

fn model() -> SharedEditorModel {
    let draft = EditorDraft::Skill(SkillDraft {
        body: "A shared instruction draft".into(),
        files: vec![SupportFile {
            path: "reference/notes.md".into(),
            content: "Reference draft".into(),
        }],
    });
    SharedEditorModel {
        instance_id: "editor-test".into(),
        request: EditorRequest {
            kind: EditorKind::Skill,
            item_id: "skill-test".into(),
            agent_id: Some("agent-test".into()),
        },
        title: "Research brief".into(),
        associations: vec!["Atlas".into(), "Lyra".into()],
        baseline: draft.clone(),
        draft,
        scope: EditScope::Shared,
        baseline_scope: EditScope::Shared,
        mode: CommitMode::Edit,
        state: EditorState::Ready,
        readonly: false,
        loading: false,
        confirm_discard: false,
        credentials: CredentialStatus::NotRequired,
        connection_status: None,
        next_fire: None,
    }
}

fn http() -> EditorDraft {
    EditorDraft::Http(HttpDraft {
        name: "Fixture".into(),
        url: "https://example.invalid/path".into(),
        method: "GET".into(),
        headers: "{}".into(),
        body_schema: "{}".into(),
        tool_name: "fixture_http".into(),
        description: "Local fixture".into(),
        auth_kind: "bearer".into(),
        response_mode: "inline".into(),
        max_response_bytes: "2097152".into(),
    })
}

fn controls() -> ModelControls {
    ModelControls {
        selection: ModelSelection::Inherit,
        tiers: fields::choices(&[
            ("balanced-fixture", "Balanced · fixture tier"),
            ("deep-fixture", "Deep work · fixture tier"),
        ]),
        configurations: fields::choices(&[(
            "configuration-fixture",
            "Example model configuration",
        )]),
        effective: "Canvas default · Balanced (fixture)".into(),
        effort: EffortSelection::Inherit,
        efforts: fields::choices(&[("off", "Off · explicit"), ("low", "Low"), ("high", "High")]),
        inherited_effort: "tier effort".into(),
        fallback: FallbackSelection::CanvasDefault,
    }
}

fn item(id: &str, name: &str, kind: EditorKind) -> AttachedItem {
    AttachedItem {
        id: id.into(),
        name: name.into(),
        detail: format!("{name} detail"),
        kind,
        human_pinned: false,
        paused: false,
    }
}

fn loadout() -> LoadoutModel {
    LoadoutModel {
        instance_id: "loadout-atlas-fixture".into(),
        agent_id: "atlas-fixture".into(),
        name: "Atlas".into(),
        role: "Research and synthesis".into(),
        model: controls(),
        scouts: Scouts::from_fn(|_| controls()),
        instructions: "Be precise about evidence and uncertainty.".into(),
        saved_instructions: "Be precise about evidence and uncertainty.".into(),
        instruction_state: EditorState::Ready,
        skills: vec![AttachedItem {
            human_pinned: true,
            ..item("skill-brief", "Research brief", EditorKind::Skill)
        }],
        integrations: vec![
            item("http-fixture", "Example HTTP", EditorKind::Http),
            item("mcp-fixture", "Example MCP", EditorKind::Mcp),
            item("schedule-fixture", "Morning review", EditorKind::Schedule),
            item("watcher-fixture", "Example watcher", EditorKind::Watcher),
        ],
        keep_workspace: true,
        workspace_status: "Protected by Keep workspace".into(),
        readonly: false,
        saving: false,
        loading: false,
        feedback: crate::ui::FeedbackState::Idle,
        picker: None,
        changed: ChangedSections::default(),
    }
}

fn render(root: fn() -> Element) -> String {
    let mut dom = VirtualDom::new(root);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

#[test]
fn clean_editor_is_a_noop_and_explicit_variant_is_a_real_change() {
    let mut model = model();
    assert!(!model.dirty());
    assert!(!model.can_apply());
    model.request.kind = EditorKind::Http;
    model.draft = http();
    model.baseline = model.draft.clone();
    model.scope = EditScope::AgentVariant;
    assert!(model.dirty());
    assert!(model.can_apply());
    model.baseline_scope = EditScope::AgentVariant;
    assert!(!model.dirty());
    assert!(!model.can_apply());
}

#[test]
fn busy_readonly_loading_conflict_and_mismatched_destination_cannot_commit() {
    let mut model = model();
    model.draft.set_field(EditorField::Body, "Changed".into());
    assert!(model.can_apply());
    model.state = EditorState::Saving;
    assert!(!model.can_apply());
    model.state = EditorState::Conflict;
    assert!(!model.can_apply());
    model.state = EditorState::Ready;
    model.readonly = true;
    assert!(!model.can_apply());
    model.readonly = false;
    model.loading = true;
    assert!(!model.can_apply());
    model.loading = false;
    model.request.kind = EditorKind::Http;
    assert!(!model.can_apply());
}

#[test]
fn skill_paths_reject_traversal_absolute_reserved_and_nontext_files() {
    for path in [
        "../notes.md",
        "/notes.md",
        "reference/../notes.md",
        "./notes.md",
        "reference//notes.md",
        "SKILL.md",
        "skill.md",
        "reference/_SATURN.YAML",
        "_saturn.yaml",
        "C:\\notes.md",
        "notes.exe",
        "notes.md\0",
    ] {
        assert!(!valid_support_path(path), "unexpected valid path: {path}");
    }
    for path in [
        "reference/notes.md",
        "examples/data.json",
        "rules.yaml",
        "intro.txt",
        "例子/说明.md",
    ] {
        assert!(valid_support_path(path), "unexpected invalid path: {path}");
    }
}

#[test]
fn supporting_files_are_validated_together_and_cannot_duplicate_paths() {
    let draft = EditorDraft::Skill(SkillDraft {
        body: String::new(),
        files: vec![
            SupportFile {
                path: "notes.md".into(),
                content: "One".into(),
            },
            SupportFile {
                path: "NOTES.md".into(),
                content: "Two".into(),
            },
        ],
    });
    assert!(draft
        .validate()
        .iter()
        .any(|i| i.message.contains("unique")));
    let draft = EditorDraft::Skill(SkillDraft {
        body: "x".repeat(1_048_577),
        files: vec![],
    });
    assert_eq!(draft.validate().len(), 1);
}

#[test]
fn http_requires_safe_url_json_and_response_limits_without_executing_requests() {
    let mut draft = http();
    assert!(draft.validate().is_empty());
    for bad in [
        "file:///etc/passwd",
        "https://user:password@example.invalid/",
        "https://",
        "https://exa mple.invalid",
    ] {
        draft.set_field(EditorField::Url, bad.into());
        assert!(draft.validate().iter().any(|i| i.field == "URL"));
    }
    draft.set_field(EditorField::Url, "https://example.invalid".into());
    draft.set_field(EditorField::Headers, "{\"number\":2}".into());
    draft.set_field(EditorField::BodySchema, "[]".into());
    draft.set_field(EditorField::MaxResponseBytes, "2097153".into());
    assert_eq!(draft.validate().len(), 3);
}

#[test]
fn shared_skill_dialog_contains_coherent_body_files_and_impact_without_rename_delete() {
    let html = render(|| rsx! { SharedEditor { model: model(), on_intent: |_| {} } });
    assert!(html.contains("Shared skill"));
    assert!(html.contains("Atlas, Lyra"));
    assert!(html.contains("A shared instruction draft"));
    assert!(html.contains("Reference draft"));
    assert!(html.contains("for=\"editor-test-Body\""));
    assert!(html.contains("id=\"editor-test-file-0-path\""));
    assert!(!html.contains("Rename"));
    assert!(!html.contains("Delete skill"));
}

#[test]
fn conflict_keeps_controlled_body_and_reset_route_while_disabling_apply() {
    let html = render(|| {
        let mut model = model();
        model
            .draft
            .set_field(EditorField::Body, "Keep this draft".into());
        model.state = EditorState::Conflict;
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    });
    assert!(html.contains("Keep this draft"));
    assert!(html.contains("Changed elsewhere. Draft kept."));
    assert!(html.contains("Reset"));
    assert!(html.contains("role=\"status\""));
}

#[test]
fn dirty_guard_and_readonly_are_explicit_not_silent_save_paths() {
    let html = render(|| {
        let mut model = model();
        model.confirm_discard = true;
        model.readonly = true;
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    });
    assert!(html.contains("Discard unapplied changes?"));
    assert!(html.contains("Keep editing"));
    assert!(html.contains("Discard changes"));
    assert!(html.contains("Read only"));
    assert!(!html.contains(">Apply<"));
}

#[test]
fn http_credentials_are_placeholder_only_and_auth_kind_is_immutable_on_edit() {
    let html = render(|| {
        let mut model = model();
        model.request.kind = EditorKind::Http;
        model.draft = http();
        model.baseline = model.draft.clone();
        model.credentials = CredentialStatus::Configured;
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    });
    assert!(html.contains("Credentials configured · write-only"));
    assert!(html.contains("Manage protected credentials"));
    assert!(html.contains("Authentication kind is fixed"));
    assert!(!html.contains("type=\"password\""));
    assert!(!html.contains("Test connection"));
}

#[test]
fn loadout_uses_one_panel_and_preserves_inherit_separate_from_explicit_off() {
    let html = render(|| {
        let model = loadout();
        rsx! { LoadoutView { model, on_intent: |_| {} } }
    });
    assert_eq!(html.matches("class=\"loadout-panel\"").count(), 1);
    assert!(html.contains("Keep workspace"));
    assert!(html.contains("Inherit · tier effort"));
    assert!(html.contains("Off · explicit"));
    for scout in Scout::ALL {
        assert!(html.contains(scout.label()));
    }
    assert_eq!(html.matches("Global – inherited").count(), 3);
    assert_eq!(html.matches("Identical to chat").count(), 3);
    assert!(!html.contains("Idle timeout"));
    assert!(!html.contains("role=\"tab\""));
    assert!(!html.contains("Overview"));
}

#[test]
fn skill_and_http_drafts_validate_and_only_http_create_applies() {
    for draft in [model().draft, http()] {
        let kind = draft.kind();
        let mut model = model();
        model.request.kind = kind;
        model.baseline = draft.clone();
        model.draft = draft;
        assert!(model.draft.validate().is_empty(), "invalid {kind:?}");
        assert!(!model.can_apply());
        model.mode = CommitMode::Create;
        assert_eq!(model.can_apply(), kind != EditorKind::Skill);
    }
}

#[test]
fn shared_skill_and_http_auth_guards_remain_stricter_than_dirty_state() {
    let mut model = model();
    model.scope = EditScope::AgentVariant;
    assert!(!model.can_apply());
    model.scope = EditScope::Shared;
    model.mode = CommitMode::Create;
    assert!(!model.can_apply());
    model.request.kind = EditorKind::Http;
    model.draft = http();
    model.baseline = model.draft.clone();
    model.mode = CommitMode::Edit;
    model.draft.set_field(EditorField::AuthKind, "basic".into());
    assert!(!model.can_apply());
    model.draft = model.baseline.clone();
    model.scope = EditScope::AgentVariant;
    model.request.agent_id = None;
    assert!(!model.can_apply());
    model.request.agent_id = Some("agent-test".into());
    assert!(model.can_apply());
}

#[test]
fn composed_loadout_leaves_its_title_and_scrolling_to_the_frame() {
    let html = render(|| {
        let mut model = loadout();
        model.readonly = true;
        rsx! { LoadoutView { model, show_heading: false, on_intent: |_| {} } }
    });
    assert!(html.contains("loadout-embedded"));
    assert!(!html.contains("<h2>Loadout</h2>"));
    assert!(html.contains("Read only"));
    assert!(html.contains("Agent instructions"));
}

#[test]
fn controlled_loadout_capabilities_hide_unsupported_mutations() {
    let html = render(|| {
        let mut model = loadout();
        model.model.selection = ModelSelection::Direct("test".into());
        model.picker = Some(AttachmentPicker {
            kind: PickerKind::Skills,
            query: String::new(),
            available: Vec::new(),
            loading: false,
            error: None,
        });
        rsx! { LoadoutView { model, on_intent: |_| {}, capabilities: LoadoutCapabilities {
            role: false, fallback: false, keep_workspace: false,
            skill_attach: false, skill_remove: false, skill_edit: false,
            integration_attach: false, integration_remove: false, integration_edit: true,
            edit_kinds: Some(vec![EditorKind::Http]),
        } } }
    });
    assert!(html.contains("Agent instructions"));
    for unavailable in [
        "Discovery role",
        "Keep workspace",
        "Add skills",
        "Add integrations",
        "Fallback",
        "Remove ",
    ] {
        assert!(
            !html.contains(unavailable),
            "unexpected unsupported control: {unavailable}"
        );
    }
    let catalogue = loadout();
    for item in catalogue.skills.iter().chain(catalogue.integrations.iter()) {
        assert_eq!(
            html.contains(&format!("Edit {}", item.name)),
            item.kind == EditorKind::Http
        );
    }
}

#[test]
fn editor_capabilities_hide_variant_response_policy_and_unsupported_auth() {
    let html = render(|| {
        let mut model = model();
        model.request.kind = EditorKind::Http;
        model.draft = http();
        model.baseline = model.draft.clone();
        rsx! { SharedEditor { model, on_intent: |_| {}, allow_agent_variant: false,
        allow_response_settings: false, http_auth_kinds: Some(vec!["none".to_string()]) } }
    });
    assert!(!html.contains("Apply changes to"));
    assert!(!html.contains("Response mode"));
    assert!(!html.contains("Response limit"));
    assert!(!html.contains("value=\"bot\""));
    assert!(html.contains("value=\"none\""));
}

#[test]
fn shared_skill_editor_can_keep_supporting_files_read_only() {
    fn app() -> Element {
        let mut model = model();
        model.draft = EditorDraft::Skill(SkillDraft {
            body: "Editable main body".into(),
            files: vec![SupportFile {
                path: "reference.md".into(),
                content: "Read-only context".into(),
            }],
        });
        rsx! { SharedEditor {model, allow_supporting_file_edit:false, on_intent:move |_| {}} }
    }
    let mut dom = VirtualDom::new(app);
    dom.rebuild_in_place();
    let html = dioxus_ssr::render(&dom);
    assert!(html.contains("Editable main body"));
    assert!(html.contains("reference.md") && html.contains("Read-only context"));
    assert!(!html.contains("Add supporting file"));
    assert!(!html.contains("Remove file 1"));
    assert!(!html.contains("File 1 content") && !html.contains("File 1 path"));
}

fn sectioned_loadout() -> LoadoutModel {
    let mut model = loadout();
    model
        .integrations
        .retain(|item| item.kind != EditorKind::Schedule);
    model.integrations.extend([
        AttachedItem {
            id: "s1".into(),
            name: "Nightly digest".into(),
            detail: "Tue 09:00".into(),
            kind: EditorKind::Schedule,
            human_pinned: false,
            paused: false,
        },
        AttachedItem {
            id: "s2".into(),
            name: "Weekly audit".into(),
            detail: "paused".into(),
            kind: EditorKind::Schedule,
            human_pinned: false,
            paused: true,
        },
    ]);
    model
}

#[test]
fn collapsed_sections_summarise_values_and_split_schedules_from_integrations() {
    let model = sectioned_loadout();
    let value = |id| section_summary(&model, id);
    assert_eq!(
        value(SectionId::Agent).unwrap().text.as_deref(),
        Some("Atlas")
    );
    assert_eq!(
        value(SectionId::Instructions).unwrap().text.as_deref(),
        Some("Be precise about evidence and uncertainty.")
    );
    assert_eq!(value(SectionId::Skills).unwrap().text.as_deref(), Some("1"));
    let integrations = model
        .integrations
        .iter()
        .filter(|i| !is_schedule(i))
        .count();
    assert_eq!(
        value(SectionId::Integrations).unwrap().text,
        Some(integrations.to_string())
    );
    // Paused schedules don't count as active.
    assert_eq!(
        value(SectionId::Schedules).unwrap().text.as_deref(),
        Some("1")
    );
    assert!(value(SectionId::Advanced).is_none());

    let mut empty = model.clone();
    empty.skills.clear();
    empty.instructions = "  \n".into();
    assert_eq!(
        section_summary(&empty, SectionId::Skills).unwrap().text,
        None
    );
    assert_eq!(
        section_summary(&empty, SectionId::Instructions)
            .unwrap()
            .text,
        None
    );

    let html = render(
        || rsx! { LoadoutView { model: sectioned_loadout(), show_heading: false, on_intent: |_| {} } },
    );
    let section = |slug: &str| {
        html.split(&format!("data-section=\"{slug}\""))
            .nth(1)
            .unwrap()
            .split("</section>")
            .next()
            .unwrap()
            .to_owned()
    };
    for slug in [
        "agent",
        "model",
        "instructions",
        "skills",
        "integrations",
        "schedules",
        "advanced",
    ] {
        assert!(html.contains(&format!("data-section=\"{slug}\"")), "{slug}");
    }
    assert!(!html.contains("data-section=\"work\""));
    let schedules = section("schedules");
    assert!(
        schedules.contains("Nightly digest")
            && schedules.contains("Weekly audit")
            && schedules.contains("paused")
    );
    assert!(!section("integrations").contains("Nightly digest"));
    assert!(html.contains("Add schedule"));
}

#[test]
fn open_state_is_shared_across_agents_and_collapsed_bodies_are_inert() {
    let mut open = OpenSections::default();
    assert!(open.is_open(SectionId::Model) && !open.is_open(SectionId::Agent));
    open.toggle(SectionId::Agent);
    open.toggle(SectionId::Model);
    assert!(open.is_open(SectionId::Agent) && !open.is_open(SectionId::Model));

    let html = render(
        || rsx! { LoadoutView { model: sectioned_loadout(), show_heading: false, on_intent: |_| {} } },
    );
    let agent = html
        .split("data-section=\"agent\"")
        .nth(1)
        .unwrap()
        .split("</section>")
        .next()
        .unwrap();
    assert!(agent.contains("aria-expanded=\"false\""));
    assert!(agent.contains("inert=\"true\""));
    assert!(agent.contains("ui-shell-branch-body"));
    // Collapsed bodies stay mounted so staged drafts survive.
    assert!(agent.contains("value=\"Atlas\""));
    let model = html
        .split("data-section=\"model\"")
        .nth(1)
        .unwrap()
        .split("</section>")
        .next()
        .unwrap();
    assert!(model.contains("aria-expanded=\"true\""));
    assert!(!model.contains("inert="));
}

#[test]
fn changed_dot_and_apply_footer_follow_unapplied_state() {
    fn view(unapplied: bool) -> Element {
        let mut model = sectioned_loadout();
        model.changed.model = unapplied;
        rsx! { LoadoutView { model, show_heading: false, on_intent: |_| {}, unapplied,
        footer: rsx! { button { "Apply changes" } } } }
    }
    let clean = render(|| view(false));
    assert!(!clean.contains("aria-label=\"Changed\""));
    let footer = clean.split("loadout-apply-footer").nth(1).unwrap();
    assert!(footer.contains("data-open=\"false\"") && footer.contains("inert=\"true\""));
    let dirty = render(|| view(true));
    let model = dirty
        .split("data-section=\"model\"")
        .nth(1)
        .unwrap()
        .split("</section>")
        .next()
        .unwrap();
    assert!(model.contains("aria-label=\"Changed\""));
    let footer = dirty
        .split("loadout-apply-footer")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(footer.contains("data-open=\"true\"") && !footer.contains("inert"));
}

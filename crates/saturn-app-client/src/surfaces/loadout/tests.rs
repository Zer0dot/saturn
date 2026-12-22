use super::panel::Picker;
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
        mode: CommitMode::Edit,
        state: EditorState::Ready,
        readonly: false,
        loading: false,
        credentials: CredentialStatus::NotRequired,
        connection_status: None,
    }
}

fn http_model() -> SharedEditorModel {
    let mut model = model();
    model.request.kind = EditorKind::Http;
    model.draft = http();
    model.baseline = model.draft.clone();
    model
}

fn http() -> EditorDraft {
    EditorDraft::Http(HttpDraft {
        name: "Fixture".into(),
        url: "https://example.invalid/path".into(),
        tool_name: "fixture_http".into(),
        description: "Local fixture".into(),
        auth_kind: "bearer".into(),
        ..Default::default()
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

fn render_with<P: Clone + 'static>(root: fn(P) -> Element, props: P) -> String {
    let mut dom = VirtualDom::new_with_props(root, props);
    dom.rebuild_in_place();
    dioxus_ssr::render(&dom)
}

fn section<'a>(html: &'a str, slug: &str) -> &'a str {
    let start = html
        .split(&format!("data-section=\"{slug}\""))
        .nth(1)
        .unwrap();
    start.split("</section>").next().unwrap()
}

#[test]
fn clean_editor_is_a_noop() {
    assert!(!model().dirty());
    assert!(!model().can_apply());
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
fn readonly_editor_is_badged_and_cannot_apply() {
    fn dirty_editor(readonly: bool) -> Element {
        let mut model = model();
        model.draft.set_field(EditorField::Body, "Changed".into());
        model.readonly = readonly;
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    }
    fn apply_button(html: &str) -> &str {
        let (before, _) = html.split_once(">Apply<").unwrap();
        before.rsplit("<button").next().unwrap()
    }
    let writable = render_with(dirty_editor, false);
    assert!(!apply_button(&writable).contains("disabled=true"));
    let html = render_with(dirty_editor, true);
    assert!(html.contains("Read only"));
    assert!(apply_button(&html).contains("disabled=true"), "{html}");
}

#[test]
fn http_credentials_are_placeholder_only_and_auth_kind_is_immutable_on_edit() {
    let html = render(|| {
        let mut model = http_model();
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
    assert_eq!(
        html.matches("class=\"loadout-panel loadout-embedded\"")
            .count(),
        1
    );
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
    model.mode = CommitMode::Create;
    assert!(!model.can_apply());
    let mut model = http_model();
    model.draft.set_field(EditorField::AuthKind, "basic".into());
    assert!(!model.can_apply());
}

#[test]
fn composed_loadout_leaves_its_title_and_scrolling_to_the_frame() {
    let html = render(|| {
        let mut model = loadout();
        model.readonly = true;
        rsx! { LoadoutView { model, on_intent: |_| {} } }
    });
    assert!(html.contains("loadout-embedded"));
    assert!(!html.contains("<h2>Loadout</h2>"));
    assert!(html.contains("Read only"));
    assert!(html.contains("Agent instructions"));
}

#[test]
fn every_attachment_can_be_removed_but_only_skills_and_http_edited() {
    let html = render(|| rsx! { LoadoutView { model: loadout(), on_intent: |_| {} } });
    for label in ["Add skills", "Add integrations", "Add schedule"] {
        assert!(html.contains(label), "{label}");
    }
    let catalogue = loadout();
    for item in catalogue.skills.iter().chain(&catalogue.integrations) {
        assert!(html.contains(&format!("Remove {}", item.name)));
        assert_eq!(
            html.contains(&format!("Edit {}", item.name)),
            matches!(item.kind, EditorKind::Skill | EditorKind::Http),
            "{}",
            item.name
        );
    }
}

#[component]
fn PickerHarness(picker: AttachmentPicker, schedules: bool) -> Element {
    rsx! { Picker { prefix: "picker-test", picker, schedules, disabled: false, on_intent: |_| {} } }
}

#[test]
fn picker_matches_name_or_detail_and_splits_schedules_from_integrations() {
    let available = vec![
        item("http-fixture", "Example HTTP", EditorKind::Http),
        AttachedItem {
            detail: "Tue 09:00".into(),
            ..item("s1", "Nightly digest", EditorKind::Schedule)
        },
    ];
    let both: &[&str] = &["Example HTTP", "Nightly digest"];
    for (kind, schedules, query, shown) in [
        (PickerKind::Integrations, false, "", &["Example HTTP"][..]),
        (PickerKind::Integrations, true, "", &["Nightly digest"][..]),
        (
            PickerKind::Integrations,
            true,
            "  TUE ",
            &["Nightly digest"][..],
        ),
        (
            PickerKind::Integrations,
            false,
            "example http",
            &["Example HTTP"][..],
        ),
        (PickerKind::Skills, false, "", both),
        (PickerKind::Integrations, false, "tue", &[][..]),
    ] {
        let picker = AttachmentPicker {
            kind,
            query: query.into(),
            available: available.clone(),
            loading: false,
            error: None,
        };
        let html = render_with(PickerHarness, PickerHarnessProps { picker, schedules });
        for name in both {
            let attach = format!("Attach {name}");
            assert_eq!(
                html.contains(&attach),
                shown.contains(name),
                "{query:?}: {name}"
            );
        }
        assert_eq!(
            html.contains("No matching items"),
            shown.is_empty(),
            "{query:?}"
        );
    }
}

#[test]
fn only_an_existing_http_definition_offers_url_inline_auth_and_a_test() {
    fn editor(mode: CommitMode) -> Element {
        let mut model = http_model();
        model.mode = mode;
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    }
    for (mode, existing) in [(CommitMode::Create, false), (CommitMode::Edit, true)] {
        let html = render_with(editor, mode);
        assert!(html.contains("value=\"bot\"") && html.contains("value=\"none\""));
        assert_eq!(html.contains("value=\"url_inline\""), existing);
        assert_eq!(html.contains("Test saved HTTP definition"), existing);
    }
}

#[test]
fn shared_skill_editor_shows_supporting_files_read_only() {
    let html = render(|| {
        let mut model = model();
        model.draft = EditorDraft::Skill(SkillDraft {
            body: "Editable main body".into(),
            files: vec![SupportFile {
                path: "reference.md".into(),
                content: "Read-only context".into(),
            }],
        });
        rsx! { SharedEditor { model, on_intent: |_| {} } }
    });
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
            detail: "Tue 09:00".into(),
            ..item("s1", "Nightly digest", EditorKind::Schedule)
        },
        AttachedItem {
            detail: "paused".into(),
            paused: true,
            ..item("s2", "Weekly audit", EditorKind::Schedule)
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

    let html = render(|| rsx! { LoadoutView { model: sectioned_loadout(), on_intent: |_| {} } });
    let slugs: Vec<_> = html
        .split("data-section=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(
        slugs,
        [
            "agent",
            "model",
            "instructions",
            "skills",
            "integrations",
            "schedules",
            "advanced"
        ]
    );
    let schedules = section(&html, "schedules");
    assert!(
        schedules.contains("Nightly digest")
            && schedules.contains("Weekly audit")
            && schedules.contains("paused")
    );
    assert!(!section(&html, "integrations").contains("Nightly digest"));
    assert!(html.contains("Add schedule"));
}

#[test]
fn open_state_is_shared_across_agents_and_collapsed_bodies_are_inert() {
    let mut open = OpenSections::default();
    assert!(open.is_open(SectionId::Model) && !open.is_open(SectionId::Agent));
    open.toggle(SectionId::Agent);
    open.toggle(SectionId::Model);
    assert!(open.is_open(SectionId::Agent) && !open.is_open(SectionId::Model));

    let html = render(|| rsx! { LoadoutView { model: sectioned_loadout(), on_intent: |_| {} } });
    let agent = section(&html, "agent");
    assert!(agent.contains("aria-expanded=\"false\""));
    assert!(agent.contains("inert=\"true\""));
    assert!(agent.contains("ui-shell-branch-body"));
    // Collapsed bodies stay mounted so staged drafts survive.
    assert!(agent.contains("value=\"Atlas\""));
    let model = section(&html, "model");
    assert!(model.contains("aria-expanded=\"true\""));
    assert!(!model.contains("inert="));
}

#[test]
fn changed_dot_and_apply_footer_follow_unapplied_state() {
    fn view(unapplied: bool) -> Element {
        let mut model = sectioned_loadout();
        model.changed.model = unapplied;
        rsx! { LoadoutView { model, on_intent: |_| {}, unapplied,
        footer: rsx! { button { "Apply changes" } } } }
    }
    let clean = render(|| view(false));
    assert!(!clean.contains("aria-label=\"Changed\""));
    let footer = clean.split("loadout-apply-footer").nth(1).unwrap();
    assert!(footer.contains("data-open=\"false\"") && footer.contains("inert=\"true\""));
    let dirty = render(|| view(true));
    assert!(section(&dirty, "model").contains("aria-label=\"Changed\""));
    let footer = dirty
        .split("loadout-apply-footer")
        .nth(1)
        .unwrap()
        .split('>')
        .next()
        .unwrap();
    assert!(footer.contains("data-open=\"true\"") && !footer.contains("inert"));
}

use super::super::sections::{SectionSession, SectionTarget};
use super::guard::Guards;
use crate::components::shell::settings_modal::codex_sign_in::sign_in_outcome;
use crate::models::*;
use saturn_app_client::surfaces::settings::providers::checklist::{
    CatalogItem, ChecklistDraft, ChecklistUi, ModalitySwitch, ModelInputs,
};
use saturn_app_client::surfaces::settings::providers::ladder::{
    effort_after_switch, middle_effort,
};
use saturn_app_client::surfaces::settings::providers::{CustomProviderDraft, FormStatus};
use std::collections::{BTreeMap, BTreeSet};

pub fn tier(name: &str) -> Option<TierName> {
    TierName::ALL.into_iter().find(|tier| tier.as_str() == name)
}

/// Draft of the whole tier ladder; `State::ladder` is `Some` only while it
/// differs from the snapshot baseline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LadderDraft {
    pub models: [String; 3],
    pub efforts: [Option<String>; 3],
    pub default_tier: TierName,
}

/// A provider row's checklist rows plus what applies to it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChecklistSource {
    pub items: Vec<CatalogItem>,
    pub discovered_at: Option<i64>,
    pub can_discover: bool,
    pub can_add: bool,
}

impl Snapshot {
    /// Checklist for a provider list row (`<builtin>` or `custom:<id>`);
    /// `None` when that row has no model checklist.
    pub fn checklist(&self, row: &str) -> Option<ChecklistSource> {
        let mut source = self.checklist_items(row)?;
        let custom = row.strip_prefix("custom:");
        let wire = custom.and_then(|id| {
            self.custom
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.wire_protocol.as_str())
        });
        let entries: std::collections::HashMap<&str, &ModelEntry> = self
            .models
            .iter()
            .filter(|m| match custom {
                Some(id) => m.provider_id.as_deref() == Some(id),
                None => m.provider == row,
            })
            .map(|m| (m.id.as_str(), m))
            .collect();
        for item in source.items.iter_mut().filter(|item| item.saved) {
            let key = match wire {
                Some(wire) => format!("{wire}::{}", item.id),
                None => item.id.clone(),
            };
            item.inputs = entries.get(key.as_str()).and_then(|m| model_inputs(m));
        }
        Some(source)
    }

    fn checklist_items(&self, row: &str) -> Option<ChecklistSource> {
        if let Some(id) = row.strip_prefix("custom:") {
            let provider = self
                .custom
                .iter()
                .find(|p| p.id == id && p.managed_by.is_none())?;
            return Some(custom_checklist(provider));
        }
        let catalog = self.catalogs.get(row)?;
        Some(ChecklistSource {
            items: catalog
                .models
                .iter()
                .map(|model| CatalogItem {
                    id: model.id.clone(),
                    label: model.label.clone(),
                    saved: !model.hidden,
                    listed: model.listed,
                    new: model.new,
                    retired: model.retired,
                    manual: false,
                    inputs: None,
                })
                .collect(),
            discovered_at: catalog.discovered_at,
            can_discover: crate::helpers::provider_models::supports_discovery(row),
            can_add: false,
        })
    }

    /// The runtime still holds a ChatGPT login that has not ended.
    pub fn sign_in_pending(&self) -> bool {
        self.codex.as_ref().is_some_and(|codex| codex.pending_login)
    }

    /// Effort levels for a catalog id; unknown ids get the older-server
    /// default (`low, medium, high`).
    pub fn levels(&self, model: &str) -> Vec<String> {
        self.models
            .iter()
            .find(|entry| entry.id == model)
            .map(ModelEntry::effort_levels)
            .unwrap_or_else(|| ["low", "medium", "high"].map(String::from).to_vec())
    }
    /// Stored ladder. Older servers without per-tier efforts fall back to the
    /// shared effort when the tier model supports it, else its middle level.
    pub fn ladder(&self) -> LadderDraft {
        let models = TierName::ALL.map(|tier| self.tiers.model(tier).to_owned());
        let efforts = match &self.tiers.efforts {
            Some(e) => [e.cheap.clone(), e.normal.clone(), e.powerful.clone()],
            None => models.clone().map(|model| {
                let levels = self.levels(&model);
                if levels.contains(&self.effort) {
                    Some(self.effort.clone())
                } else {
                    middle_effort(&levels)
                }
            }),
        };
        LadderDraft {
            models,
            efforts,
            default_tier: self.default_tier,
        }
    }
}

/// A registry entry's native-input switches; `None` on older Saturn.
pub fn model_inputs(entry: &ModelEntry) -> Option<ModelInputs> {
    let modalities = entry.input_modalities.as_ref()?;
    Some(ModelInputs {
        model: entry.genai_name.clone(),
        switches: modalities.states().map(|state| ModalitySwitch {
            enabled: state.enabled,
            forced: (state.source == "override").then_some(state.enabled),
            discovered: state.source == "discovered",
            unsupported: state.source == "unsupported",
        }),
    })
}

/// Wire protocols whose providers list models at OpenAI's `GET models`.
pub fn lists_models(wire_protocol: &str) -> bool {
    matches!(wire_protocol, "openai" | "openai_resp")
}

/// Discovered ids in listing order, then registered ids discovery lacks.
pub(super) fn custom_checklist(provider: &CustomProvider) -> ChecklistSource {
    use std::collections::{HashMap, HashSet};
    let discovery = provider.discovery.as_ref();
    let labels: HashMap<&str, &str> = provider
        .models
        .iter()
        .map(|m| (m.model_id.as_str(), m.display_label.as_str()))
        .collect();
    let new: HashSet<&str> = discovery
        .map(|d| d.new_models.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let retired: HashSet<&str> = discovery
        .map(|d| d.retired.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let listed = discovery.map(|d| d.models.as_slice()).unwrap_or_default();
    let mut placed: HashSet<&str> = HashSet::with_capacity(listed.len());
    let mut items: Vec<CatalogItem> = Vec::with_capacity(listed.len() + provider.models.len());
    for id in listed {
        if !placed.insert(id.as_str()) {
            continue;
        }
        let label = labels.get(id.as_str());
        items.push(CatalogItem {
            id: id.clone(),
            label: label.map(|l| l.to_string()).unwrap_or_default(),
            saved: label.is_some(),
            listed: true,
            new: new.contains(id.as_str()),
            ..Default::default()
        });
    }
    for model in &provider.models {
        if !placed.insert(model.model_id.as_str()) {
            continue;
        }
        let retired = retired.contains(model.model_id.as_str());
        items.push(CatalogItem {
            id: model.model_id.clone(),
            label: model.display_label.clone(),
            saved: true,
            retired,
            manual: discovery.is_some() && !retired,
            ..Default::default()
        });
    }
    ChecklistSource {
        items,
        discovered_at: discovery.map(|d| d.discovered_at),
        can_discover: lists_models(&provider.wire_protocol),
        can_add: true,
    }
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub keys: ProviderKeysSummary,
    pub custom: Vec<CustomProvider>,
    pub models: Vec<ModelEntry>,
    pub tiers: TierModels,
    pub default_tier: TierName,
    pub effort: String,
    pub context: ModelContextResponse,
    pub codex: Option<CodexStatus>,
    /// Checklists of keyed, discovery-capable built-in providers.
    pub catalogs: BTreeMap<String, ProviderCatalog>,
}
#[derive(Clone, Default)]
pub struct ContextDraft {
    pub baseline: ModelContextOverride,
    pub max: String,
    pub threshold: String,
    pub retain: String,
    pub output: String,
}
impl ContextDraft {
    pub fn new(baseline: ModelContextOverride) -> Self {
        fn text(value: Option<impl ToString>) -> String {
            value.map(|value| value.to_string()).unwrap_or_default()
        }
        Self {
            max: text(baseline.max_tokens),
            threshold: text(baseline.compact_threshold),
            retain: text(baseline.retain_percent),
            output: text(baseline.max_output_tokens),
            baseline,
        }
    }
    pub fn dirty(&self) -> bool {
        let clean = Self::new(self.baseline.clone());
        (&self.max, &self.threshold, &self.retain, &self.output)
            != (&clean.max, &clean.threshold, &clean.retain, &clean.output)
    }
}
#[derive(Clone, Default)]
pub struct State {
    pub session: Option<SectionSession>,
    pub guards: Guards,
    pub snapshot: Option<Snapshot>,
    pub loading: bool,
    pub load_generation: u64,
    pub error: Option<String>,
    pub testing: bool,
    pub(super) test_generation: u64,
    pub created_provider: Option<String>,
    pub query: String,
    pub chosen: String,
    pub keys: BTreeMap<String, String>,
    pub custom: CustomProviderDraft,
    pub selected: BTreeSet<String>,
    /// Staged checklist edits per provider row id.
    pub checklists: BTreeMap<String, ChecklistDraft>,
    pub checklist_ui: BTreeMap<String, ChecklistUi>,
    pub contexts: BTreeMap<String, ContextDraft>,
    pub redirect: String,
    pub authorize_url: Option<String>,
    pub ladder: Option<LadderDraft>,
    /// Selected provider list row id.
    pub row: String,
}
impl State {
    /// Apply one ladder edit to the current draft; a draft equal to the
    /// stored ladder is dropped so the change count returns to zero.
    pub fn edit_ladder(&mut self, edit: impl FnOnce(&mut LadderDraft, &Snapshot)) -> bool {
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        if self.guards.busy() {
            return false;
        }
        let base = snapshot.ladder();
        let mut draft = self.ladder.clone().unwrap_or_else(|| base.clone());
        edit(&mut draft, snapshot);
        let dirty = draft != base;
        self.ladder = dirty.then_some(draft);
        self.guards.edit("tier:ladder", dirty)
    }
    /// Apply one checklist edit; an emptied draft drops so nothing is pending.
    pub fn edit_checklist(
        &mut self,
        row: &str,
        edit: impl FnOnce(&mut ChecklistDraft, &[CatalogItem], &mut ChecklistUi),
    ) -> bool {
        if self.guards.busy() {
            return false;
        }
        let Some(source) = self.snapshot.as_ref().and_then(|s| s.checklist(row)) else {
            return false;
        };
        let mut draft = self.checklists.remove(row).unwrap_or_default();
        edit(
            &mut draft,
            &source.items,
            self.checklist_ui.entry(row.into()).or_default(),
        );
        let dirty = !draft.is_empty();
        if dirty {
            self.checklists.insert(row.into(), draft);
        }
        self.guards.edit(&format!("models:{row}"), dirty)
    }
    pub fn set_tier_model(&mut self, tier: TierName, model: &str) -> bool {
        let index = TierName::ALL.iter().position(|t| *t == tier).unwrap_or(0);
        self.edit_ladder(|draft, snapshot| {
            let old = snapshot.levels(&draft.models[index]);
            let new = snapshot.levels(model);
            draft.efforts[index] = effort_after_switch(&old, &new, draft.efforts[index].as_deref());
            draft.models[index] = model.into();
        })
    }
    pub fn reset_session(&mut self, session: Option<SectionSession>) {
        *self = Self {
            session,
            ..Default::default()
        };
    }
    pub fn begin_test(&mut self) -> Option<u64> {
        if self.testing || self.guards.busy() {
            return None;
        }
        self.test_generation += 1;
        self.testing = true;
        self.guards.targets.entry("custom:new".into()).or_default();
        Some(self.test_generation)
    }
    pub fn current_test(&self, ticket: u64) -> bool {
        self.testing && self.test_generation == ticket
    }
    pub fn cancel_test(&mut self, ticket: u64) -> bool {
        if !self.current_test(ticket) {
            return false;
        }
        self.testing = false;
        true
    }
    pub fn finish_test(&mut self, ticket: u64, result: Result<Vec<String>, ()>) -> bool {
        if !self.current_test(ticket) {
            return false;
        }
        self.testing = false;
        let form = self.guards.targets.entry("custom:new".into()).or_default();
        match result {
            Ok(models) => {
                form.error = None;
                form.note = Some(format!("Model-list request succeeded ({} models). This does not verify inference or every model.", models.len()));
                self.custom.discovered = models.into_iter().map(|id| (id, false)).collect();
                self.selected.clear();
            }
            Err(()) => {
                form.note = None;
                form.error = Some("Connection/model-list check failed. Existing configuration is unchanged; manual model entry remains available after saving.".into());
            }
        }
        true
    }
    pub fn status(&self, id: &str) -> FormStatus {
        self.guards.status(id, self.loading)
    }
    pub fn targets(&self) -> Vec<SectionTarget> {
        self.guards.section_targets(label)
    }
    pub fn sign_in_pending(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(Snapshot::sign_in_pending)
    }
    /// Shows a fetched snapshot, closing the sign-in step once the runtime no
    /// longer holds the login; returns whether it did.
    pub fn adopt(&mut self, fresh: Snapshot) -> bool {
        let ended = self.sign_in_pending() && !fresh.sign_in_pending();
        if ended {
            self.redirect.clear();
            self.authorize_url = None;
            let outcome = sign_in_outcome(fresh.codex.as_ref())
                .map(String::from)
                .map_err(String::from);
            self.guards.report("codex:login", outcome);
        }
        self.snapshot = Some(fresh);
        ended
    }
    /// Drops the staged input a settled or discarded target owned.
    pub(super) fn clear_draft(&mut self, id: &str) {
        self.keys.remove(id);
        if id == "custom:new" {
            self.custom = CustomProviderDraft::default();
            self.created_provider = None;
            self.selected.clear();
        }
        if id == "codex:login" {
            self.redirect.clear();
        }
        if let Some(row) = id.strip_prefix("models:") {
            self.checklists.remove(row);
        }
        if let Some(key) = id.strip_prefix("context:") {
            self.contexts.remove(key);
        }
        if id == "tier:ladder" {
            self.ladder = None;
        }
    }
    pub fn discard(&mut self, id: &str) -> bool {
        if !self.guards.discard(id) {
            return false;
        }
        self.clear_draft(id);
        if id == "custom:new" {
            self.testing = false;
            self.test_generation += 1;
        }
        if id == "codex:login" {
            self.authorize_url = None;
        }
        true
    }
}
/// Guard-target prefixes this section owns, with their close-prompt labels.
const MODEL_TARGETS: [(&str, &str); 7] = [
    ("context:", "Model context override"),
    ("provider:", "Provider key"),
    ("custom:", "Custom provider"),
    ("models:", "Models"),
    ("discover:", "Model discovery"),
    ("tier:", "Tier model setting"),
    ("codex:", "Codex sign-in"),
];

pub fn is_model_target(id: &str) -> bool {
    MODEL_TARGETS
        .iter()
        .any(|(prefix, _)| id.starts_with(prefix))
}

pub fn label(id: &str) -> String {
    MODEL_TARGETS
        .iter()
        .find(|(prefix, _)| id.starts_with(prefix))
        .map_or("Model setting", |(_, label)| label)
        .into()
}

/// Guard target of one model's input-override save on a provider row.
pub fn inputs_target(row: &str, model: &str) -> String {
    format!("inputs:{row}:{model}")
}

#[cfg(test)]
mod tests {
    use super::super::actions::refuse;
    use super::*;
    #[test]
    fn context_drafts_preserve_blank_inheritance_and_compare_all_siblings() {
        let mut draft = ContextDraft::new(ModelContextOverride {
            max_tokens: Some(8000),
            ..Default::default()
        });
        assert!(!draft.dirty());
        assert!(draft.threshold.is_empty());
        draft.retain = "30".into();
        assert!(draft.dirty());
        assert_eq!(draft.max, "8000");
    }

    #[test]
    fn session_replacement_clears_all_credentials_and_invalidates_reused_ticket_number() {
        let first = SectionSession {
            user_id: "human".into(),
            epoch: 1,
        };
        let next = SectionSession {
            user_id: "human".into(),
            epoch: 2,
        };
        let mut state = State {
            session: Some(first.clone()),
            ..Default::default()
        };
        state
            .keys
            .insert("provider:openai".into(), "synthetic-secret".into());
        state.custom.key = "synthetic-secret".into();
        state.redirect = "synthetic-code".into();
        let old_ticket = state.guards.begin("provider:openai").unwrap();
        state.reset_session(Some(next.clone()));
        let reused_ticket = state.guards.begin("provider:openai").unwrap();
        assert_eq!(old_ticket, reused_ticket);
        assert_ne!(state.session.as_ref(), Some(&first));
        assert_eq!(state.session.as_ref(), Some(&next));
        assert!(state.keys.is_empty());
        assert!(state.custom.key.is_empty());
        assert!(state.redirect.is_empty());
    }
    /// `(connected, needs_relogin)`: no credential, a refused one, a good one.
    const ABSENT: (bool, bool) = (false, false);
    const REFUSED: (bool, bool) = (true, true);
    const WORKING: (bool, bool) = (true, false);

    fn codex((connected, needs_relogin): (bool, bool), pending_login: bool) -> Snapshot {
        Snapshot {
            codex: Some(CodexStatus {
                connected,
                needs_relogin,
                pending_login,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A sign-in in progress: consent link out, an address typed in, and a
    /// paste that was refused.
    fn signing_in(before: (bool, bool)) -> State {
        let mut state = State::default();
        state.adopt(codex(before, true));
        state.authorize_url = Some("https://auth.example".into());
        state.guards.edit("codex:login", true);
        state.redirect = "synthetic-code".into();
        let ticket = state.guards.begin("codex:login").unwrap();
        state
            .guards
            .finish("codex:login", ticket, Err("That link is stale".into()));
        state
    }

    fn assert_step_closed(state: &State) {
        assert!(!state.sign_in_pending());
        assert!(state.redirect.is_empty());
        assert_eq!(state.authorize_url, None);
        let target = &state.guards.targets["codex:login"];
        assert!(!target.dirty && !target.unknown, "nothing left to guard");
    }

    #[test]
    fn a_sign_in_that_ends_closes_its_step_and_says_what_is_known() {
        let connected = Some("Sign-in ended. ChatGPT is connected.");
        let failed = Some("ChatGPT sign-in didn't complete. Start it again.");
        for (before, after, note, error) in [
            (ABSENT, WORKING, connected, None),
            (REFUSED, WORKING, connected, None),
            (WORKING, WORKING, connected, None),
            (ABSENT, ABSENT, None, failed),
            (REFUSED, REFUSED, None, failed),
        ] {
            let mut state = signing_in(before);
            assert!(!state.adopt(codex(before, true)));
            assert!(state.sign_in_pending());
            assert!(state.authorize_url.is_some());

            assert!(state.adopt(codex(after, false)));
            assert_step_closed(&state);
            let status = state.status("codex:login");
            assert_eq!(status.note.as_deref(), note, "{before:?} {after:?}");
            assert_eq!(status.error.as_deref(), error, "{before:?} {after:?}");
        }
    }

    #[test]
    fn a_declined_re_sign_in_is_an_error_though_the_old_credential_works() {
        use crate::models::SignInOutcome;
        for outcome in [SignInOutcome::Declined, SignInOutcome::Failed] {
            let mut state = signing_in(WORKING);
            let mut fresh = codex(WORKING, false);
            fresh.codex.as_mut().unwrap().last_sign_in = Some(outcome);
            assert!(state.adopt(fresh));
            assert_step_closed(&state);
            let status = state.status("codex:login");
            assert_eq!(status.note, None, "{outcome:?}");
            let error = status.error.expect("an error");
            assert!(error.contains("still works"), "{error}");
        }
    }

    #[test]
    fn a_refused_address_keeps_its_draft_only_while_the_login_lives() {
        for ended in [false, true] {
            let mut state = signing_in(WORKING);
            let ticket = state.guards.begin("codex:login").unwrap();
            let fresh = Some(codex(WORKING, !ended));
            let message = "OpenAI rejected it".to_string();
            refuse(&mut state, "codex:login", ticket, message, fresh);

            let status = state.status("codex:login");
            assert_eq!(status.error.as_deref(), Some("OpenAI rejected it"));
            assert_eq!(status.note, None);
            assert!(!status.pending);
            if ended {
                assert_step_closed(&state);
            } else {
                assert_eq!(state.redirect, "synthetic-code");
                assert!(state.guards.targets["codex:login"].dirty);
            }
        }
    }

    #[test]
    fn root_discard_invalidates_held_test_success_and_failure_before_a_new_draft() {
        for response in [Ok(vec!["stale-model".to_string()]), Err(())] {
            let mut state = State::default();
            state.custom.name = "old draft".into();
            state.custom.key = "synthetic-old-secret".into();
            state.guards.edit("custom:new", true);
            let old = state.begin_test().unwrap();
            assert!(
                !state.targets()[0].pending,
                "read/test is not a pending write"
            );
            assert!(
                state.discard("custom:new"),
                "root guard can acknowledge discard"
            );
            assert!(!state.testing);
            assert!(state.custom.key.is_empty());
            state.custom.name = "new draft".into();
            state.guards.edit("custom:new", true);
            assert!(!state.finish_test(old, response.clone()));
            assert!(state.custom.discovered.is_empty());
            assert!(state.guards.targets["custom:new"].note.is_none());
            assert!(state.guards.targets["custom:new"].error.is_none());
            let new = state.begin_test().unwrap();
            assert_ne!(old, new);
            assert!(!state.finish_test(old, response));
            assert!(
                state.current_test(new),
                "old response cannot release newer test"
            );
            assert_eq!(state.custom.name, "new draft");
            assert!(state.finish_test(new, Ok(vec!["new-model".into()])));
            assert!(!state.testing);
            assert_eq!(state.custom.discovered, vec![("new-model".into(), false)]);
        }
    }
    #[test]
    fn test_failure_releases_only_its_own_ticket_and_keeps_draft() {
        let mut state = State::default();
        state.custom.name = "draft".into();
        let ticket = state.begin_test().unwrap();
        assert!(state.begin_test().is_none());
        assert!(state.finish_test(ticket, Err(())));
        assert!(!state.testing);
        assert_eq!(state.custom.name, "draft");
        assert!(state.guards.targets["custom:new"].error.is_some());
        assert!(!state.guards.targets["custom:new"].unknown);
        assert!(!state.finish_test(ticket, Ok(vec!["late".into()])));
    }
    #[test]
    fn target_summary_does_not_include_credential_input() {
        let mut state = State::default();
        state
            .keys
            .insert("provider:openai".into(), "synthetic-secret".into());
        state.guards.edit("provider:openai", true);
        assert!(!format!("{:?}", state.targets()).contains("synthetic-secret"));
        assert!(state.discard("provider:openai"));
        assert!(state.keys.is_empty());
    }
    #[test]
    fn model_targets_route_to_this_section_with_their_labels() {
        for (id, owned, expected) in [
            ("context:m", true, "Model context override"),
            ("provider:openai", true, "Provider key"),
            ("custom:new", true, "Custom provider"),
            ("models:openai", true, "Models"),
            ("discover:openai", true, "Model discovery"),
            ("tier:cheap", true, "Tier model setting"),
            ("codex:oauth", true, "Codex sign-in"),
            ("github:pat", false, "Model setting"),
            ("inputs:openai:m", false, "Model setting"),
        ] {
            assert_eq!(is_model_target(id), owned, "{id}");
            assert_eq!(label(id), expected, "{id}");
        }
        for name in ["cheap", "normal", "powerful"] {
            assert_eq!(tier(name).map(|tier| tier.as_str()), Some(name));
        }
        assert_eq!(tier("x"), None);
    }
}

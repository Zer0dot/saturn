use super::super::sections::{SectionSession, SectionTarget};
use super::guard::Guards;
use crate::models::*;
use saturn_app_client::surfaces::settings::providers::checklist::{
    CatalogItem, ChecklistDraft, ChecklistUi, ModalitySwitch, ModelInputs,
};
use saturn_app_client::surfaces::settings::providers::ladder::{
    effort_after_switch, middle_effort,
};
use saturn_app_client::surfaces::settings::providers::{CustomProviderDraft, FormStatus};
use std::collections::{BTreeMap, BTreeSet};

pub const TIER_ORDER: [TierName; 3] = [TierName::Cheap, TierName::Normal, TierName::Powerful];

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

impl Snapshot {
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
        let models = [
            self.tiers.cheap.clone(),
            self.tiers.normal.clone(),
            self.tiers.powerful.clone(),
        ];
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
    pub claude: Option<ClaudeStatus>,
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
        Self {
            max: baseline
                .max_tokens
                .map(|value| value.to_string())
                .unwrap_or_default(),
            threshold: baseline
                .compact_threshold
                .map(|value| value.to_string())
                .unwrap_or_default(),
            retain: baseline
                .retain_percent
                .map(|value| value.to_string())
                .unwrap_or_default(),
            output: baseline
                .max_output_tokens
                .map(|value| value.to_string())
                .unwrap_or_default(),
            baseline,
        }
    }
    pub fn dirty(&self) -> bool {
        let original = Self::new(self.baseline.clone());
        (&self.max, &self.threshold, &self.retain, &self.output)
            != (
                &original.max,
                &original.threshold,
                &original.retain,
                &original.output,
            )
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
    pub claude_code: String,
    pub claude_authorize_url: Option<String>,
    pub claude_epoch: u64,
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
        let index = TIER_ORDER.iter().position(|t| *t == tier).unwrap_or(0);
        self.edit_ladder(|draft, snapshot| {
            let old = snapshot.levels(&draft.models[index]);
            let new = snapshot.levels(model);
            draft.efforts[index] = effort_after_switch(&old, &new, draft.efforts[index].as_deref());
            draft.models[index] = model.into();
        })
    }
    pub fn invalidate_claude(&mut self) {
        self.claude_code.clear();
        self.claude_authorize_url = None;
        self.guards.targets.remove("claude:login");
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.claude = crate::models::status_after_auth_invalidation(snapshot.claude.take());
        }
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
        let target = self.guards.targets.get(id).cloned().unwrap_or_default();
        FormStatus {
            pending: self.guards.busy() || self.loading,
            dirty: target.dirty,
            error: target.error,
            note: target.note,
        }
    }
    pub fn targets(&self) -> Vec<SectionTarget> {
        self.guards
            .targets
            .iter()
            .map(|(id, target)| SectionTarget {
                id: id.clone(),
                label: label(id),
                dirty: target.dirty,
                pending: target.pending,
                needs_guard: target.unknown,
                error: target.error.clone(),
            })
            .collect()
    }
    pub fn discard(&mut self, id: &str) -> bool {
        if !self.guards.discard(id) {
            return false;
        }
        self.keys.remove(id);
        if id == "custom:new" {
            self.testing = false;
            self.test_generation += 1;
            self.custom = CustomProviderDraft::default();
            self.created_provider = None;
            self.selected.clear();
        }
        if id == "codex:login" {
            self.redirect.clear();
            self.authorize_url = None;
        }
        if let Some(row) = id.strip_prefix("models:") {
            self.checklists.remove(row);
        }
        if id == "claude:login" {
            self.claude_code.clear();
            self.claude_authorize_url = None;
        }
        if let Some(key) = id.strip_prefix("context:") {
            self.contexts.remove(key);
        }
        if id == "tier:ladder" {
            self.ladder = None;
        }
        true
    }
}
pub fn same_session(current: &Option<SectionSession>, expected: &SectionSession) -> bool {
    current.as_ref() == Some(expected)
}

pub fn label(id: &str) -> String {
    if id.starts_with("context:") {
        "Model context override".into()
    } else if id.starts_with("provider:") {
        "Provider key".into()
    } else if id.starts_with("custom:") {
        "Custom provider".into()
    } else if id.starts_with("models:") {
        "Model checklist".into()
    } else if id.starts_with("discover:") {
        "Model discovery".into()
    } else if id.starts_with("tier:") {
        "Tier model setting".into()
    } else if id.starts_with("claude:") {
        "Claude sign-in".into()
    } else if id.starts_with("codex:") {
        "Codex sign-in".into()
    } else {
        "Model setting".into()
    }
}

#[cfg(test)]
mod tests {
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
        assert!(!same_session(&state.session, &first));
        assert!(same_session(&state.session, &next));
        assert!(state.keys.is_empty());
        assert!(state.custom.key.is_empty());
        assert!(state.redirect.is_empty());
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
}

#[cfg(test)]
mod claude_tests {
    use super::*;
    #[test]
    fn invalidation_clears_paste_and_consent_and_retires_stale_completion() {
        let mut state = State {
            claude_code: "secret#state".into(),
            claude_authorize_url: Some("https://consent.example".into()),
            snapshot: Some(Snapshot {
                claude: Some(ClaudeStatus {
                    connected: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ticket = state.guards.begin("claude:login").unwrap();
        state.invalidate_claude();
        assert!(state.claude_code.is_empty());
        assert!(state.claude_authorize_url.is_none());
        assert!(!state.guards.current("claude:login", ticket));
        assert!(state.snapshot.unwrap().claude.unwrap().needs_relogin);
    }
    #[test]
    fn unmount_and_discard_clear_secret_paste_without_touching_codex() {
        let mut state = State {
            claude_code: "secret#state".into(),
            redirect: "codex redirect".into(),
            ..Default::default()
        };
        state.guards.edit("claude:login", true);
        assert!(state.discard("claude:login"));
        assert!(state.claude_code.is_empty());
        assert_eq!(state.redirect, "codex redirect");
        state.claude_code = "other#secret".into();
        state.reset_session(None);
        assert!(state.claude_code.is_empty());
    }
}

/// Guard target of one model's input-override save on a provider row.
pub fn inputs_target(row: &str, model: &str) -> String {
    format!("inputs:{row}:{model}")
}

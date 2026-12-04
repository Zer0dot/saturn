use super::*;
use crate::models::parse_override_inputs;

pub(crate) fn confirm(message: &str) -> bool {
    web_sys::window()
        .and_then(|window| window.confirm_with_message(message).ok())
        .unwrap_or(false)
}
fn target(action: &ProviderIntent) -> Option<String> {
    use ProviderIntent::*;
    Some(match action {
        SaveKey(id) | RemoveKey(id) | Discover(id) if is_builtin(id) => {
            format!("provider:{id}")
        }
        SaveCustomKey(id) | RemoveCustom(id) => format!("custom:{id}"),
        SaveModels(row) => format!("models:{row}"),
        Rediscover(row) => format!("discover:{row}"),
        ModelInputs(row, model, _) => inputs_target(row, model),
        CreateCustom | TestCustom => "custom:new".into(),
        ClaudeStart | ClaudeComplete | ClaudeRefresh | ClaudeLogout => "claude:login".into(),
        CodexStart | CodexComplete | CodexRefresh | CodexLogout => "codex:login".into(),
        ApplyLadder => "tier:ladder".into(),
        SaveContext(key) | ResetContext(key) => format!("context:{key}"),
        _ => return None,
    })
}
#[derive(Default)]
struct Outcome {
    note: String,
    authorization: Option<String>,
    /// Set by a rediscovery: whether the listed set changed.
    discovered: Option<bool>,
}

/// Confirms a save that unregisters custom models, as removing one does;
/// hiding a built-in model keeps it dispatchable, so it needs none.
pub(super) fn removal_confirmation(state: &State, row: &str) -> Option<String> {
    if !row.starts_with("custom:") {
        return None;
    }
    let items = state.snapshot.as_ref()?.checklist(row)?.items;
    let (_, remove) = state.checklists.get(row)?.payload(&items);
    match remove.len() {
        0 => None,
        1 => Some("Remove 1 custom model? Saturn applies its existing reference-healing behavior to future requests.".into()),
        n => Some(format!("Remove {n} custom models? Saturn applies its existing reference-healing behavior to future requests.")),
    }
}

/// What a failed input-override save tells the user.
pub(super) fn input_override_error(error: &str) -> String {
    match server_message(error) {
        Some(message) => format!("Input override not saved: {message}"),
        None => "Input override failed or its outcome is uncertain; reload before retrying.".into(),
    }
}

/// The server's reason, capitalized, else `fallback` (network or no body).
fn server_reason(error: &str, fallback: &str) -> String {
    let Some(message) = server_message(error).filter(|m| !m.trim().is_empty()) else {
        return fallback.into();
    };
    let mut chars = message.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>());
    first.unwrap_or_default() + chars.as_str()
}

/// The server's own message from a verbose API error, when it carries one.
fn server_message(error: &str) -> Option<String> {
    let body = &error[error.find('{')?..];
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("error")?
        .as_str()
        .map(String::from)
}
/// Adopts the canonical snapshot fetched after a successful action.
fn settle(state: &mut State, target: &str, ticket: u64, outcome: Outcome, fresh: Snapshot) {
    state.snapshot = Some(fresh);
    {
        state.keys.remove(target);
        if target == "custom:new" {
            state.custom = Default::default();
            state.created_provider = None;
            state.selected.clear();
        }
        if let Some(row) = target.strip_prefix("models:") {
            state.checklists.remove(row);
        }
        if let (Some(row), Some(changed)) = (target.strip_prefix("discover:"), outcome.discovered) {
            let note = state
                .snapshot
                .as_ref()
                .and_then(|s| s.checklist(row))
                .map(|source| checklist::rerun_note(&source.items, changed));
            state.checklist_ui.entry(row.into()).or_default().note = note;
        }
        if let Some(key) = target.strip_prefix("context:") {
            state.contexts.remove(key);
        }
        if target == "claude:login" {
            state.claude_code.clear();
        }
        if target == "codex:login" {
            state.redirect.clear();
        }
        if target == "tier:ladder" {
            state.ladder = None;
        }
    }
    if let Some(url) = outcome.authorization {
        if target == "claude:login" {
            state.claude_authorize_url = Some(url);
        } else {
            state.authorize_url = Some(url);
        }
    }
    state.guards.finish(target, ticket, Ok(outcome.note));
}

impl Context {
    pub(super) fn action(mut self, action: ProviderIntent) {
        if !self.live() || self.state.peek().loading {
            return;
        }
        let Some(target) = target(&action) else {
            return;
        };
        use ProviderIntent::*;
        let confirmation = match &action {
            RemoveKey(_) => Some("Remove Saturn's stored provider key? A deployment-supplied key may remain active. Models and future requests may be affected; this does not revoke the remote key."),
            RemoveCustom(_) => Some("Remove this custom provider and its models? Future requests using them may be affected. This does not revoke the upstream credential."),
            CodexLogout => Some("Disconnect ChatGPT from Saturn? Future Codex requests will require sign-in again."),
            _ => None,
        }
        .map(String::from)
        .or_else(|| match &action {
            SaveModels(row) => removal_confirmation(&self.state.peek(), row),
            _ => None,
        });
        if confirmation.is_some_and(|message| !confirm(&message)) || !self.live() {
            return;
        }
        if matches!(action, CreateCustom) && self.state.peek().testing {
            return;
        }
        if matches!(action, TestCustom) {
            self.test();
            return;
        }
        if matches!(action, CreateCustom)
            && (self.state.peek().created_provider.is_some()
                || self
                    .state
                    .peek()
                    .guards
                    .targets
                    .get(&target)
                    .is_some_and(|status| status.unknown))
        {
            self.state.write().guards.targets.entry(target).or_default().error = Some("A previous create outcome needs reconciliation. Refresh to inspect saved providers, then discard this draft before starting another provider; no duplicate create was sent.".into());
            return;
        }
        let Some(ticket) = self.state.write().guards.begin(&target) else {
            return;
        };
        if target == "claude:login" {
            self.state.write().claude_epoch = self.claude_revision.peek().invalidation_epoch();
            self.claude_revision.write().begin();
        }
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        spawn(async move {
            if !self.current(&expected, &target, ticket) {
                return;
            }
            let result = self.perform(action, &expected, &target, ticket).await;
            if !self.current(&expected, &target, ticket) {
                return;
            }
            match result {
                Ok(outcome) => {
                    let fresh = fetch().await;
                    if !self.current(&expected, &target, ticket) {
                        return;
                    }
                    let mut state = self.state;
                    let mut state = state.write();
                    match fresh {
                        Ok(fresh) => {
                            if target == "claude:login" {
                                // Retire background reads that began before this exchange completed.
                                self.claude_revision.write().begin();
                                *self.claude_status.write() = fresh.claude.clone();
                            }
                            settle(&mut state, &target, ticket, outcome, fresh);
                        }
                        Err(_) => {
                            state.guards.finish(&target, ticket, Err("The request may have applied, but canonical refresh failed. Draft retained; reload before retrying.".into()));
                        }
                    }
                }
                Err(message) => {
                    self.state
                        .write()
                        .guards
                        .finish(&target, ticket, Err(message));
                }
            }
        });
    }
    async fn perform(
        mut self,
        action: ProviderIntent,
        expected: &SectionSession,
        target: &str,
        ticket: u64,
    ) -> Result<Outcome, String> {
        let fresh = fetch().await.map_err(|_| {
            "Preflight refresh failed. Nothing was changed; draft retained.".to_string()
        })?;
        if !self.current(expected, target, ticket) {
            return Err("Session or target changed.".into());
        }
        let draft = {
            let state = self.state.peek();
            State {
                keys: state
                    .keys
                    .get(target)
                    .map(|key| [(target.to_string(), key.clone())].into_iter().collect())
                    .unwrap_or_default(),
                custom: if matches!(&action, ProviderIntent::CreateCustom) {
                    state.custom.clone()
                } else {
                    Default::default()
                },
                selected: if matches!(&action, ProviderIntent::CreateCustom) {
                    state.selected.clone()
                } else {
                    Default::default()
                },
                claude_code: if matches!(&action, ProviderIntent::ClaudeComplete) {
                    state.claude_code.clone()
                } else {
                    String::new()
                },
                redirect: if matches!(&action, ProviderIntent::CodexComplete) {
                    state.redirect.clone()
                } else {
                    String::new()
                },
                checklists: match &action {
                    ProviderIntent::SaveModels(row) => state
                        .checklists
                        .get(row)
                        .map(|draft| [(row.clone(), draft.clone())].into_iter().collect())
                        .unwrap_or_default(),
                    _ => Default::default(),
                },
                snapshot: state.snapshot.clone(),
                contexts: match &action {
                    ProviderIntent::SaveContext(key) => state
                        .contexts
                        .get(key)
                        .map(|draft| [(key.clone(), draft.clone())].into_iter().collect())
                        .unwrap_or_default(),
                    _ => Default::default(),
                },
                ..Default::default()
            }
        };
        use ProviderIntent::*;
        let mut outcome = Outcome {
            note: "Saved and refreshed from Saturn.".into(),
            ..Default::default()
        };
        let result = match action {
            SaveKey(id) => {
                let key = draft
                    .keys
                    .get(target)
                    .filter(|key| !key.trim().is_empty())
                    .ok_or("Enter a new key.")?;
                outcome.note = "Key saved; connectivity not tested.".into();
                api::set_provider_key(&id, key).await
            }
            RemoveKey(id) => {
                outcome.note = "Stored key removed; effective configuration refreshed.".into();
                api::delete_provider_key(&id).await
            }
            Discover(id) => {
                if !supports_discovery(&id) {
                    return Err(
                        "This provider does not support model discovery; use its current catalog."
                            .into(),
                    );
                }
                let changed = api::discover_provider_models(&id).await.map_err(|e| {
                    server_reason(&e, "Model discovery failed; existing catalog retained.")
                })?;
                outcome.note = if changed {
                    "Model catalog updated."
                } else {
                    "Model catalog already current."
                }
                .into();
                Ok(())
            }
            CreateCustom => {
                let custom = &draft.custom;
                if custom.name.trim().is_empty() || custom.url.trim().is_empty() {
                    return Err("Display name and base URL are required.".into());
                }
                let protocol = if custom.protocol.is_empty() {
                    "openai"
                } else {
                    &custom.protocol
                };
                if !["openai", "openai_resp", "anthropic", "gemini"].contains(&protocol) {
                    return Err("Choose a supported protocol.".into());
                }
                let id = api::create_custom_provider(&custom.name, &custom.url, protocol, &custom.key).await.map_err(|e| server_reason(&e, "Provider could not be saved; draft retained. No successful connection test is implied."))?;
                if !self.current(expected, target, ticket) {
                    return Err(
                        "Session changed after provider creation; refresh to inspect the result."
                            .into(),
                    );
                }
                self.state.write().created_provider = Some(id.clone());
                let mut failed = Vec::new();
                for model in &draft.selected {
                    if !self.current(expected, target, ticket) {
                        return Err("Session changed after provider creation; reload to inspect the result.".into());
                    }
                    if api::add_custom_model(&id, model, model).await.is_err() {
                        failed.push(model.clone());
                    }
                }
                outcome.note = if failed.is_empty() {
                    "Provider and selected models saved; connectivity is not verified by saving."
                        .into()
                } else {
                    format!("Provider saved; these model IDs failed: {}. Add them manually in the saved provider.", failed.join(", "))
                };
                Ok(())
            }
            SaveCustomKey(id) => {
                let provider = fresh
                    .custom
                    .iter()
                    .find(|provider| provider.id == id && provider.managed_by.is_none())
                    .ok_or("Provider no longer exists or is managed by sign-in.")?;
                let key = draft
                    .keys
                    .get(target)
                    .filter(|key| !key.trim().is_empty())
                    .ok_or("Enter a replacement key.")?;
                api::update_custom_provider_key(
                    &id,
                    &provider.display_name,
                    &provider.base_url,
                    &provider.wire_protocol,
                    key,
                )
                .await
            }
            RemoveCustom(id) => {
                if !fresh
                    .custom
                    .iter()
                    .any(|provider| provider.id == id && provider.managed_by.is_none())
                {
                    return Err("Provider no longer exists or is sign-in managed.".into());
                }
                api::delete_custom_provider(&id).await
            }
            SaveModels(row) => {
                let seen = draft
                    .snapshot
                    .as_ref()
                    .and_then(|s| s.checklist(&row))
                    .ok_or("This provider's models are no longer listed. Reload.")?;
                let now = fresh
                    .checklist(&row)
                    .ok_or("Provider no longer exists or is sign-in managed.")?;
                let staged = draft
                    .checklists
                    .get(&row)
                    .ok_or("No model changes to save.")?;
                let (add, remove) = staged.reconcile(&seen.items, &now.items);
                if add.is_empty() && remove.is_empty() {
                    outcome.note = "Models already match.".into();
                    return Ok(outcome);
                }
                let saved = match row.strip_prefix("custom:") {
                    Some(id) => api::batch_custom_models(id, &add, &remove).await,
                    None => api::update_provider_catalog(&row, &remove, &add).await,
                };
                saved.map_err(|error| match server_message(&error) {
                    Some(message) => format!("Nothing was saved: {message}"),
                    None => "Save failed or its outcome is uncertain. Changes kept; reload before retrying.".into(),
                })?;
                outcome.note = "Models saved.".into();
                return Ok(outcome);
            }
            ModelInputs(_, model, value) => {
                if !fresh.models.iter().any(|m| m.genai_name == model) {
                    return Err("This model is no longer listed. Reload.".into());
                }
                api::put_model_modalities(&model, value)
                    .await
                    .map_err(|error| input_override_error(&error))?;
                outcome.note = "Input override saved.".into();
                return Ok(outcome);
            }
            Rediscover(row) => {
                let changed = match row.strip_prefix("custom:") {
                    Some(id) => api::discover_custom_provider(id).await,
                    None if supports_discovery(&row) => api::discover_provider_models(&row).await,
                    None => return Err("This provider does not support model discovery.".into()),
                }
                .map_err(|error| match server_message(&error) {
                    Some(message) => format!("Discovery failed; previous list kept. {message}"),
                    None => "Discovery failed; previous list kept.".into(),
                })?;
                outcome.discovered = Some(changed);
                outcome.note = "Discovery complete.".into();
                return Ok(outcome);
            }
            ClaudeStart => {
                self.state.write().claude_code.clear();
                self.state.write().claude_authorize_url = None;
                let url = api::start_claude_login()
                    .await
                    .map_err(|e| server_reason(&e, "Could not start Claude sign-in. Try again."))?;
                if !url.starts_with("https://") {
                    return Err("Unexpected consent URL; sign-in was not opened.".into());
                }
                outcome.authorization = Some(url);
                Ok(())
            }
            ClaudeComplete => {
                // Consume the code before dispatch and never echo exchange errors.
                self.state.write().claude_code.clear();
                self.state.write().claude_authorize_url = None;
                api::complete_claude_login(&draft.claude_code)
                    .await
                    .map_err(|_| {
                        "Claude sign-in failed or expired. Start again for a new code#state."
                            .to_string()
                    })
            }
            ClaudeRefresh => {
                if !fresh
                    .claude
                    .as_ref()
                    .is_some_and(|s| s.connected && !s.needs_relogin)
                {
                    return Err("Reconnect Claude before refreshing models.".into());
                }
                let result = api::refresh_claude_models().await.map_err(|e| server_reason(&e, "Claude model refresh failed; saved models retained. Reconnect if sign-in expired."))?;
                outcome.note = format!(
                    "{} Claude models; catalog {}.",
                    result.count,
                    if result.changed {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                Ok(())
            }
            ClaudeLogout => {
                self.state.write().claude_authorize_url = None;
                self.state.write().claude_code.clear();
                api::logout_claude().await
            }
            CodexStart => {
                let url = api::start_codex_login().await.map_err(|e| server_reason(&e, "Could not start Codex sign-in. Callback port may be busy; refresh status and retry."))?;
                if !url.starts_with("https://") {
                    return Err("Unexpected consent URL; sign-in was not opened.".into());
                }
                outcome.authorization = Some(url);
                outcome.note = "Sign-in started, not completed. Open provider consent, then refresh or paste the redirect address.".into();
                Ok(())
            }
            CodexComplete => {
                if draft.redirect.trim().is_empty() {
                    return Err("Paste the complete redirect address.".into());
                }
                api::complete_codex_login(draft.redirect.trim()).await
            }
            CodexRefresh => {
                let result = api::refresh_codex_models().await.map_err(|e| server_reason(&e, "Codex model refresh failed; saved models retained. Reconnect if sign-in expired."))?;
                outcome.note = format!(
                    "{} Codex models; catalog {}.",
                    result.count,
                    if result.changed {
                        "updated"
                    } else {
                        "unchanged"
                    }
                );
                Ok(())
            }
            CodexLogout => {
                self.state.write().authorize_url = None;
                api::logout_codex().await
            }
            ApplyLadder => {
                let draft = self
                    .state
                    .peek()
                    .ladder
                    .clone()
                    .ok_or("No tier changes to apply.")?;
                let body = ladder_body(&draft, &fresh)?;
                if body.as_object().is_some_and(|body| body.is_empty()) {
                    outcome.note = "Tier settings already match.".into();
                    return Ok(outcome);
                }
                api::apply_tier_settings(&body)
                    .await
                    .map_err(|error| ladder_error(&error))?;
                outcome.note = "Tier settings applied.".into();
                return Ok(outcome);
            }
            SaveContext(key) => {
                let context = draft
                    .contexts
                    .get(&key)
                    .ok_or("No context draft to apply.")?;
                if fresh
                    .context
                    .overrides
                    .get(&key)
                    .cloned()
                    .unwrap_or_default()
                    != context.baseline
                {
                    return Err("This model's saved overrides changed. Reload this draft before applying; input retained.".into());
                }
                let value = parse_override_inputs(
                    &key,
                    &context.max,
                    &context.threshold,
                    &context.retain,
                    &context.output,
                    &fresh.context.global,
                    fresh.context.discovered.get(&key),
                )?;
                if value.is_unset() {
                    api::delete_model_context(&key).await
                } else {
                    api::set_model_context(
                        &key,
                        value.max_tokens,
                        value.compact_threshold,
                        value.retain_percent,
                        value.max_output_tokens,
                    )
                    .await
                }
            }
            ResetContext(key) => api::delete_model_context(&key).await,
            _ => return Err("Unsupported action.".into()),
        };
        result.map_err(|e| {
            server_reason(
                &e,
                "Request failed or its outcome is uncertain. Draft retained; reload to reconcile before retrying.",
            )
        })?;
        Ok(outcome)
    }
    fn cancel_test(mut self, expected: &SectionSession, ticket: u64) {
        let owns_session = state::same_session(&self.state.peek().session, expected);
        if owns_session {
            self.state.write().cancel_test(ticket);
        }
    }
    fn test(mut self) {
        if !self.live() || self.state.peek().guards.busy() {
            return;
        }
        let draft = self.state.peek().custom.clone();
        if draft.url.trim().is_empty() {
            self.state
                .write()
                .guards
                .targets
                .entry("custom:new".into())
                .or_default()
                .error = Some("Enter a base URL before checking the connection.".into());
            return;
        }
        let Some(expected) = self.state.peek().session.clone() else {
            return;
        };
        let Some(ticket) = self.state.write().begin_test() else {
            return;
        };
        spawn(async move {
            if !self.accepts(&expected) || !self.state.peek().current_test(ticket) {
                self.cancel_test(&expected, ticket);
                return;
            }
            let result = api::test_custom_provider(&draft.url, &draft.key).await;
            if !self.accepts(&expected) || !self.state.peek().current_test(ticket) {
                self.cancel_test(&expected, ticket);
                return;
            }
            let models = match result {
                Ok(result) if result.ok => Ok(result.models),
                _ => Err(()),
            };
            self.state.write().finish_test(ticket, models);
        });
    }
}

/// One atomic `POST /settings/tier-models` body: only fields that differ from
/// the freshly read ladder; a changed model always carries its effort.
pub(super) fn ladder_body(
    draft: &state::LadderDraft,
    fresh: &Snapshot,
) -> Result<serde_json::Value, String> {
    let base = fresh.ladder();
    let mut body = serde_json::Map::new();
    let mut efforts = serde_json::Map::new();
    for (index, tier) in state::TIER_ORDER.iter().enumerate() {
        let name = tier.as_str();
        let model_changed = draft.models[index] != base.models[index];
        if model_changed {
            if !fresh
                .models
                .iter()
                .any(|entry| entry.id == draft.models[index] && entry.dispatchable)
            {
                return Err(format!(
                    "Choose a currently available {name} model. Nothing was applied."
                ));
            }
            body.insert(name.into(), draft.models[index].clone().into());
        }
        if model_changed || draft.efforts[index] != base.efforts[index] {
            efforts.insert(name.into(), draft.efforts[index].clone().into());
        }
    }
    if !efforts.is_empty() {
        body.insert("efforts".into(), efforts.into());
    }
    if draft.default_tier != base.default_tier {
        body.insert("default_tier".into(), draft.default_tier.as_str().into());
    }
    Ok(body.into())
}

fn ladder_error(error: &str) -> String {
    if error.contains("unsupported_effort") {
        "A tier's effort isn't supported by its model. Nothing was applied; draft kept.".into()
    } else if error.contains("unknown_model") {
        "A chosen model isn't available. Nothing was applied; draft kept.".into()
    } else {
        "Apply failed or its outcome is uncertain. Draft kept; refresh before retrying.".into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn server_message_reads_the_runtime_error_field() {
        let verbose = r#"batch_custom_models returned 409: {"error":"m1: name taken","code":"genai_name_taken"}"#;
        assert_eq!(
            super::server_message(verbose).as_deref(),
            Some("m1: name taken")
        );
        assert_eq!(super::server_message("request failed"), None);
    }

    #[test]
    fn codex_sign_in_failure_shows_the_server_reason() {
        let verbose = r#"complete_codex_login returned 409: {"error":"that sign-in link is stale — start the sign-in again","code":"stale_login"}"#;
        assert_eq!(
            super::server_reason(verbose, "uncertain"),
            "That sign-in link is stale — start the sign-in again"
        );
        let network = "complete_codex_login request failed: TypeError";
        assert_eq!(super::server_reason(network, "uncertain"), "uncertain");
    }

    #[test]
    fn rejected_input_override_shows_the_server_reason() {
        let verbose = r#"put_model_modalities returned 400: {"error":"this model's wire cannot carry audio natively","code":"unsupported_modality"}"#;
        assert_eq!(
            super::input_override_error(verbose),
            "Input override not saved: this model's wire cannot carry audio natively"
        );
        assert!(super::input_override_error("network down").contains("uncertain"));
    }

    #[test]
    fn each_model_saves_under_its_own_guard_target() {
        use super::ProviderIntent::ModelInputs;
        let a = super::target(&ModelInputs(
            "custom:or".into(),
            "openai::a".into(),
            [None; 3],
        ));
        let b = super::target(&ModelInputs(
            "custom:or".into(),
            "openai::b".into(),
            [None; 3],
        ));
        assert_ne!(a, b);
        assert_eq!(a.as_deref(), Some("inputs:custom:or:openai::a"));
    }

    #[test]
    fn saved_override_adopts_the_refetched_models() {
        use crate::models::ModelEntry;
        let entry = |source: &str| -> ModelEntry {
            serde_json::from_value(serde_json::json!({
                "id": "openai::savant", "genai_name": "openai::savant",
                "provider": "custom", "provider_id": "subq", "label": "savant",
                "dispatchable": true,
                "input_modalities": {
                    "image": {"enabled": true, "source": source},
                    "pdf": {"enabled": false, "source": "builtin"},
                    "audio": {"enabled": false, "source": "unsupported"}
                }
            }))
            .unwrap()
        };
        let snapshot = |source| super::Snapshot {
            models: vec![entry(source)],
            ..Default::default()
        };
        let mut state = super::State {
            snapshot: Some(snapshot("builtin")),
            ..Default::default()
        };
        let target = super::inputs_target("custom:subq", "openai::savant");
        let ticket = state.guards.begin(&target).unwrap();
        let outcome = super::Outcome {
            note: "Input override saved.".into(),
            ..Default::default()
        };
        super::settle(&mut state, &target, ticket, outcome, snapshot("override"));
        let models = &state.snapshot.as_ref().unwrap().models;
        let image = &models[0].input_modalities.as_ref().unwrap().image;
        assert_eq!(image.source, "override");
        let guard = &state.guards.targets[&target];
        assert!(!guard.pending);
        assert_eq!(guard.error, None);
    }
}

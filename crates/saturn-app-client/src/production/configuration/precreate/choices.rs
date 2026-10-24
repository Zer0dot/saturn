//! Agent overrides pin actual model values, never the tier selector's names.
//! Tier settings may reference operator aliases omitted from the public catalog.
pub(super) fn model_choices(
    default_model: String,
    tier_models: &[(&str, &str)],
    catalog: impl IntoIterator<Item = (String, String)>,
    current: Option<&str>,
) -> Vec<(String, String)> {
    let mut choices = vec![(
        String::new(),
        format!("Inherit Canvas default · {default_model}"),
    )];
    for (tier, model) in tier_models {
        if !model.is_empty() && !choices.iter().any(|(id, _)| id == model) {
            choices.push((
                model.to_string(),
                format!("Pin current {tier} model · {model}"),
            ));
        }
    }
    for (id, label) in catalog {
        if !choices.iter().any(|(existing, _)| existing == &id) {
            choices.push((id, label));
        }
    }
    if let Some(model) = current {
        if !choices.iter().any(|(id, _)| id == model) {
            choices.push((model.to_string(), format!("{model} · current draft")));
        }
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_shortcuts_pin_the_configured_value_not_a_rejected_tier_literal() {
        let choices = model_choices(
            "operator-alias".into(),
            &[
                ("cheap", "operator-alias"),
                ("normal", "operator-alias"),
                ("powerful", "openai::large"),
            ],
            [
                ("openai::small".into(), "Small".into()),
                ("openai::large".into(), "Large".into()),
            ],
            None,
        );
        assert_eq!(
            choices
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["", "operator-alias", "openai::large", "openai::small"]
        );
        assert!(choices[1].1.contains("Pin current cheap model"));
        for rejected in ["cheap", "normal", "powerful"] {
            assert!(!choices.iter().any(|(id, _)| id == rejected));
        }
    }

    #[test]
    fn unhydrated_tiers_add_no_invented_options_and_existing_draft_remains_visible() {
        let choices = model_choices(
            String::new(),
            &[("cheap", ""), ("normal", "")],
            [],
            Some("previous::model"),
        );
        assert_eq!(choices.len(), 2);
        assert_eq!(
            choices[1],
            (
                "previous::model".into(),
                "previous::model · current draft".into()
            )
        );
    }
}

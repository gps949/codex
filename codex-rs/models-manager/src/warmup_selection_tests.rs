use super::is_unusable_warmup_model_error;
use super::select_default_warmup_model;
use super::select_warmup_model;
use super::select_warmup_models;
use super::warmup_models_catalog;
use super::warmup_supported_effort;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelInfoUpgrade;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use pretty_assertions::assert_eq;

fn model(
    slug: &str,
    priority: i32,
    visibility: ModelVisibility,
    upgrade_to: Option<&str>,
    efforts: &[ReasoningEffort],
    specialty: Option<&str>,
) -> ModelInfo {
    let mut info = crate::model_info::model_info_from_slug(slug);
    info.priority = priority;
    info.visibility = visibility;
    info.model_specialty = specialty.map(str::to_string);
    info.upgrade = upgrade_to.map(|model| ModelInfoUpgrade {
        model: model.to_string(),
        migration_markdown: String::new(),
        retirement_at: None,
    });
    info.supported_reasoning_levels = efforts
        .iter()
        .map(|effort| ReasoningEffortPreset {
            effort: effort.clone(),
            description: effort.as_str().to_string(),
        })
        .collect();
    info.default_reasoning_level = efforts.first().cloned();
    info
}

#[test]
fn select_default_uses_lowest_priority_list_model() {
    let catalog = ModelsResponse {
        models: vec![
            model(
                "frontier",
                /*priority*/ 1,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::High],
                None,
            ),
            model(
                "affordable",
                /*priority*/ 8,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low, ReasoningEffort::Medium],
                None,
            ),
            model(
                "old-mini",
                /*priority*/ 23,
                ModelVisibility::Hide,
                Some("affordable"),
                &[ReasoningEffort::Low],
                None,
            ),
        ],
    };

    let selected = select_default_warmup_model(&catalog).expect("model");
    assert_eq!(selected.slug, "frontier");
    assert_eq!(
        warmup_supported_effort(&selected),
        Some(ReasoningEffort::High)
    );
}

#[test]
fn select_default_skips_specialty_and_chatgpt_unsupported_list_models() {
    let catalog = ModelsResponse {
        models: vec![
            model(
                "gpt-5.2",
                /*priority*/ 1,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
            model(
                "cyber",
                /*priority*/ 2,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                Some("cyber"),
            ),
            model(
                "capable",
                /*priority*/ 7,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
        ],
    };
    let selected = select_default_warmup_model(&catalog).expect("model");
    assert_eq!(selected.slug, "capable");
}

#[test]
fn warmup_supported_effort_uses_the_lowest_supported_level() {
    let mut info = model(
        "m",
        /*priority*/ 1,
        ModelVisibility::List,
        None,
        &[
            ReasoningEffort::Medium,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Ultra,
        ],
        None,
    );
    info.default_reasoning_level = Some(ReasoningEffort::Medium);

    assert_eq!(
        warmup_supported_effort(&info),
        Some(ReasoningEffort::Minimal)
    );
}

#[test]
fn select_default_returns_none_when_only_ineligible_models_exist() {
    let catalog = ModelsResponse {
        models: vec![model(
            "frontier-hidden",
            /*priority*/ 1,
            ModelVisibility::Hide,
            None,
            &[ReasoningEffort::Low],
            None,
        )],
    };
    assert_eq!(select_default_warmup_model(&catalog), None);
}

#[test]
fn bundled_catalog_selects_picker_default_chatgpt_capable_model() {
    let catalog = warmup_models_catalog(/*preferred*/ None);
    let selected = select_warmup_model(&catalog, /*preferred_slug*/ None).expect("bundled model");
    // Standby warmup spends the affordable list model, not the picker default.
    assert_eq!(selected.slug, "gpt-6-luna");
    assert_eq!(
        warmup_supported_effort(&selected),
        Some(ReasoningEffort::Low)
    );
}

#[test]
fn bundled_catalog_skips_reserve_and_chatgpt_unsupported_warmup_models() {
    let catalog = warmup_models_catalog(/*preferred*/ None);
    let selected = select_warmup_model(&catalog, /*preferred_slug*/ None).expect("bundled model");
    assert_eq!(selected.slug, "gpt-6-luna");
    assert_ne!(selected.slug, "gpt-reserve");
    assert_ne!(selected.slug, "gpt-5.2");
    assert_ne!(selected.slug, "gpt-5.5");
}

#[test]
fn select_warmup_model_prefers_capable_session_slug() {
    let catalog = ModelsResponse {
        models: vec![
            model(
                "gpt-6.3-astra",
                /*priority*/ 1,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
            model(
                "gpt-5.6-sol",
                /*priority*/ 9,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
        ],
    };
    let selected =
        select_warmup_model(&catalog, Some("gpt-5.6-sol")).expect("session model should win");
    assert_eq!(selected.slug, "gpt-5.6-sol");
}

#[test]
fn select_warmup_model_ignores_reserve_session_slug() {
    let catalog = warmup_models_catalog(/*preferred*/ None);
    let selected = select_warmup_model(&catalog, Some("gpt-reserve")).expect("fallback");
    assert_ne!(selected.slug, "gpt-reserve");
    assert_eq!(selected.slug, "gpt-6-luna");
}

#[test]
fn select_warmup_model_ignores_chatgpt_unsupported_session_slug() {
    let catalog = warmup_models_catalog(/*preferred*/ None);
    let selected = select_warmup_model(&catalog, Some("gpt-5.2")).expect("fallback");
    assert_ne!(selected.slug, "gpt-5.2");
    assert_ne!(selected.slug, "gpt-5.5");
    assert_eq!(selected.slug, "gpt-6-luna");
}

#[test]
fn select_warmup_models_ignores_unknown_session_slug() {
    let catalog = ModelsResponse {
        models: vec![
            model(
                "frontier",
                /*priority*/ 1,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
            model(
                "spare",
                /*priority*/ 6,
                ModelVisibility::List,
                None,
                &[ReasoningEffort::Low],
                None,
            ),
        ],
    };
    let selected = select_warmup_models(&catalog, Some("does-not-exist"));
    assert_eq!(
        selected
            .iter()
            .map(|model| model.slug.as_str())
            .collect::<Vec<_>>(),
        vec!["frontier", "spare"]
    );
    assert!(selected.iter().all(|model| model.slug != "does-not-exist"));
}

#[test]
fn select_warmup_models_keeps_session_and_catalog_default() {
    let catalog = warmup_models_catalog(/*preferred*/ None);
    let selected = select_warmup_models(&catalog, Some("gpt-5.6-sol"));
    assert_eq!(selected[0].slug, "gpt-6-luna");
    assert_eq!(selected[1].slug, "gpt-5.6-sol");
    assert!(selected.iter().any(|model| model.slug == "gpt-6.3-astra"));
    assert!(selected.iter().all(|model| {
        model.slug != "gpt-5.2" && model.slug != "gpt-5.5" && model.slug != "gpt-reserve"
    }));
}

#[test]
fn is_unusable_warmup_model_error_matches_chatgpt_and_missing_slugs() {
    assert!(is_unusable_warmup_model_error(
        "api error 400: The 'gpt-5.2' model is not supported when using Codex with a ChatGPT account."
    ));
    assert!(is_unusable_warmup_model_error(
        "Model not found gpt-does-not-exist"
    ));
    assert!(!is_unusable_warmup_model_error(
        "api error 400: invalid_request_error: tools must not be empty"
    ));
}

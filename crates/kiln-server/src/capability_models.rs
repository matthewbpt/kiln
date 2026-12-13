//! Which of a provider's models `orchestrator_capabilities` lists, and how a `search` narrows them
//! (T3's `listCapabilityModels`, `apps/server/src/mcp/OrchestratorMcpService.ts`).
//!
//! The search is split into words. A word naming the provider ("codex", "claude", "agent" in
//! "claudeAgent") selects that provider rather than filtering its models; the other words must
//! all appear in a model's slug or name. Without model words, small official catalogs are listed
//! whole and other providers are cut to [`LISTED_MODEL_LIMIT`], keeping pinned models.

use kiln_providers::models::{OptionDescriptor, ProviderModel};
use serde_json::{Value, json};

/// Drivers whose catalogs are small and official, so every model is listed.
const FULL_CATALOG_DRIVERS: [&str; 4] = ["codex", "claudeAgent", "muse", "grok"];
/// How many models a large catalog lists, and how many a search returns.
pub(crate) const LISTED_MODEL_LIMIT: usize = 8;

/// The provider being listed.
pub(crate) struct CatalogProvider<'a> {
    pub instance_id: &'a str,
    pub driver: &'a str,
    pub display_name: &'a str,
}

/// The search's words, lower-cased (T3 splits on whitespace).
pub(crate) fn search_terms(search: Option<&str>) -> Vec<String> {
    search
        .map(|s| {
            s.to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn model_wire(model: &ProviderModel, favorite: bool) -> Value {
    let mut wire = json!({"id": model.slug});
    if model.name.to_lowercase() != model.slug.to_lowercase() {
        wire["label"] = json!(model.name);
    }
    if let Some(capabilities) = &model.capabilities
        && !capabilities.option_descriptors.is_empty()
    {
        wire["options"] = Value::Array(
            capabilities
                .option_descriptors
                .iter()
                .map(|descriptor| {
                    let (id, values, default) = match descriptor {
                        OptionDescriptor::Select {
                            id,
                            options,
                            current_value,
                            ..
                        } => (
                            id,
                            json!(options.iter().map(|choice| &choice.id).collect::<Vec<_>>()),
                            current_value
                                .as_ref()
                                .filter(|value| !value.is_empty())
                                .or_else(|| {
                                    options
                                        .iter()
                                        .find(|choice| choice.is_default == Some(true))
                                        .map(|choice| &choice.id)
                                })
                                .map(|value| json!(value)),
                        ),
                        OptionDescriptor::Boolean {
                            id, current_value, ..
                        } => (
                            id,
                            json!([false, true]),
                            current_value.map(|value| json!(value)),
                        ),
                    };
                    let mut option = json!({"id": id, "values": values});
                    if let Some(default) = default {
                        option["default"] = default;
                    }
                    option
                })
                .collect(),
        );
    }
    if favorite {
        wire["favorite"] = json!(true);
    }
    wire
}

/// The models to list, in catalog order, and how many were left out.
pub(crate) fn list_capability_models<'m>(
    provider: &CatalogProvider<'_>,
    models: &'m [ProviderModel],
    preferences: &Value,
    search_terms: &[String],
    is_pinned: impl Fn(&ProviderModel) -> bool,
) -> (Vec<&'m ProviderModel>, usize) {
    let array = |key| {
        preferences[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let hidden = array("hiddenModels");
    let order = array("modelOrder");
    let mut models: Vec<_> = models
        .iter()
        .filter(|model| {
            model.is_custom || !hidden.iter().any(|slug| slug.as_str() == Some(&model.slug))
        })
        .collect();
    models.sort_by_key(|model| {
        order
            .iter()
            .position(|slug| slug.as_str() == Some(&model.slug))
            .unwrap_or(order.len())
    });
    let provider_text = format!(
        "{} {} {}",
        provider.instance_id, provider.driver, provider.display_name
    )
    .to_lowercase();
    // Whole ids like "codex-work" and their parts both name the provider.
    let provider_words: Vec<&str> = provider_text
        .split_whitespace()
        .chain(provider_text.split(|c: char| !c.is_alphanumeric()))
        .collect();
    let model_text = |m: &ProviderModel| format!("{} {}", m.slug, m.name).to_lowercase();
    // Part of a provider word names the provider unless a model matches it.
    let model_terms: Vec<&str> = search_terms
        .iter()
        .map(String::as_str)
        .filter(|term| {
            !provider_words.contains(term)
                && (!provider_text.contains(term)
                    || models.iter().any(|m| model_text(m).contains(term)))
        })
        .collect();
    if !model_terms.is_empty() {
        let matches: Vec<&ProviderModel> = models
            .iter()
            .copied()
            .filter(|m| {
                let text = model_text(m);
                model_terms.iter().all(|term| text.contains(term))
            })
            .collect();
        let omitted = matches.len().saturating_sub(LISTED_MODEL_LIMIT);
        return (
            matches.into_iter().take(LISTED_MODEL_LIMIT).collect(),
            omitted,
        );
    }
    let limit = if FULL_CATALOG_DRIVERS.contains(&provider.driver) {
        usize::MAX
    } else {
        LISTED_MODEL_LIMIT
    };
    let mut current = 0;
    let listed: Vec<_> = models
        .iter()
        .copied()
        .filter(|model| {
            if model.is_legacy == Some(true) {
                return is_pinned(model);
            }
            let visible = current < limit;
            current += 1;
            visible || is_pinned(model)
        })
        .collect();
    let omitted = models.len() - listed.len();
    (listed, omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(slug: &str, name: &str) -> ProviderModel {
        ProviderModel {
            slug: slug.to_owned(),
            name: name.to_owned(),
            short_name: None,
            is_custom: false,
            is_legacy: None,
            is_default: None,
            supports_text_generation: None,
            capabilities: None,
        }
    }

    fn codex_models() -> Vec<ProviderModel> {
        vec![
            model("gpt-6.2-sol", "GPT-6.2-Sol"),
            model("gpt-6.2-astra", "GPT-6.2-Astra"),
            model("gpt-6.1-sol", "GPT-6.1-Sol"),
        ]
    }

    const CODEX: CatalogProvider<'static> = CatalogProvider {
        instance_id: "codex",
        driver: "codex",
        display_name: "Codex",
    };
    const CLAUDE: CatalogProvider<'static> = CatalogProvider {
        instance_id: "claudeAgent",
        driver: "claudeAgent",
        display_name: "Claude",
    };

    fn slugs(search: &str, provider: &CatalogProvider, models: &[ProviderModel]) -> Vec<String> {
        let terms = search_terms(Some(search));
        let (listed, _) = list_capability_models(provider, models, &Value::Null, &terms, |_| false);
        listed.iter().map(|m| m.slug.clone()).collect()
    }

    #[test]
    fn options_and_favorite_match_the_capabilities_wire_shape() {
        use kiln_providers::models::{ModelCapabilities, OptionChoice};
        let mut entry = model("example", "Example");
        entry.capabilities = Some(ModelCapabilities {
            option_descriptors: vec![
                OptionDescriptor::Select {
                    id: "reasoningEffort".into(),
                    label: "Reasoning".into(),
                    options: vec![OptionChoice {
                        id: "high".into(),
                        label: "High".into(),
                        is_default: Some(true),
                    }],
                    current_value: None,
                },
                OptionDescriptor::Boolean {
                    id: "fastMode".into(),
                    label: "Fast".into(),
                    current_value: Some(false),
                },
            ],
        });
        assert_eq!(
            model_wire(&entry, true),
            json!({
                "id": "example", "favorite": true,
                "options": [
                    {"id": "reasoningEffort", "values": ["high"], "default": "high"},
                    {"id": "fastMode", "values": [false, true], "default": false}
                ]
            })
        );
    }

    #[test]
    fn preferences_order_and_hide_before_limiting_search() {
        let mut models: Vec<_> = (0..12)
            .map(|i| model(&format!("m{i}"), "Example"))
            .collect();
        models[11].is_custom = true;
        let provider = CatalogProvider {
            instance_id: "acp",
            driver: "acp",
            display_name: "ACP",
        };
        let preferences = json!({"hiddenModels": ["m0", "m11"], "modelOrder": ["m11", "m10"]});
        let (listed, omitted) = list_capability_models(
            &provider,
            &models,
            &preferences,
            &search_terms(Some("example")),
            |_| false,
        );
        assert_eq!(
            listed.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["m11", "m10", "m1", "m2", "m3", "m4", "m5", "m6"]
        );
        assert_eq!(omitted, 3);
    }

    #[test]
    fn a_provider_word_with_a_model_word_filters_that_providers_models() {
        let models = codex_models();
        assert_eq!(
            slugs("codex gpt", &CODEX, &models),
            ["gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.1-sol"]
        );
        assert_eq!(
            slugs("codex sol", &CODEX, &models),
            ["gpt-6.2-sol", "gpt-6.1-sol"]
        );
    }

    #[test]
    fn every_model_word_must_match_somewhere_in_slug_or_name() {
        let models = codex_models();
        assert_eq!(slugs("6.2 sol", &CODEX, &models), ["gpt-6.2-sol"]);
        assert_eq!(slugs("GPT-6.2-SOL", &CODEX, &models), ["gpt-6.2-sol"]);
    }

    #[test]
    fn the_provider_name_alone_lists_its_whole_catalog() {
        let models = codex_models();
        assert_eq!(slugs("codex", &CODEX, &models).len(), 3);
        // "agent" is part of "claudeAgent" and no model matches it, so it names the provider.
        let claude = vec![model("opus", "Opus 5.5"), model("sonnet", "Sonnet 5.5")];
        assert_eq!(slugs("agent", &CLAUDE, &claude), ["opus", "sonnet"]);
    }

    #[test]
    fn another_providers_name_filters_this_one_to_nothing() {
        let claude = vec![model("opus", "Opus 5.5")];
        assert!(slugs("codex", &CLAUDE, &claude).is_empty());
    }

    #[test]
    fn large_catalogs_are_cut_to_the_limit_keeping_pinned_models() {
        let provider = CatalogProvider {
            instance_id: "opencode",
            driver: "opencode",
            display_name: "OpenCode",
        };
        let models: Vec<ProviderModel> = (0..12)
            .map(|i| model(&format!("m{i}"), &format!("M{i}")))
            .collect();
        let (listed, omitted) =
            list_capability_models(&provider, &models, &Value::Null, &[], |m| m.slug == "m10");
        assert_eq!(listed.len(), LISTED_MODEL_LIMIT + 1);
        assert_eq!(listed.last().unwrap().slug, "m10");
        assert_eq!(omitted, 3);

        let terms = search_terms(Some("m"));
        let (listed, omitted) =
            list_capability_models(&provider, &models, &Value::Null, &terms, |_| false);
        assert_eq!((listed.len(), omitted), (LISTED_MODEL_LIMIT, 4));
    }

    #[test]
    fn small_official_catalogs_are_listed_whole() {
        let models: Vec<ProviderModel> = (0..12)
            .map(|i| model(&format!("m{i}"), &format!("M{i}")))
            .collect();
        let (listed, omitted) =
            list_capability_models(&CLAUDE, &models, &Value::Null, &[], |_| false);
        assert_eq!((listed.len(), omitted), (12, 0));
    }
}

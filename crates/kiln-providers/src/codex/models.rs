//! `model/list` → the provider model catalog (`mapCodexModelCapabilities`).

use serde_json::Value;

use crate::models::{ModelCapabilities, OptionChoice, OptionDescriptor, ProviderModel};

const DEFAULT_SERVICE_TIER: &str = "default";

/// Maps one page of `model/list`'s `data`.
pub fn listed_models(page: &Value) -> Vec<ProviderModel> {
    page["data"]
        .as_array()
        .map(|models| models.iter().filter_map(listed_model).collect())
        .unwrap_or_default()
}

fn listed_model(model: &Value) -> Option<ProviderModel> {
    let slug = model["model"].as_str()?;
    let name = model["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(slug);
    Some(ProviderModel {
        slug: slug.to_string(),
        name: name.to_string(),
        short_name: None,
        is_custom: false,
        is_legacy: None,
        is_default: model["isDefault"].as_bool().filter(|d| *d),
        supports_text_generation: model["supportsTextGeneration"].as_bool(),
        capabilities: Some(ModelCapabilities {
            option_descriptors: option_descriptors(model),
        }),
    })
}

fn option_descriptors(model: &Value) -> Vec<OptionDescriptor> {
    let mut descriptors = Vec::new();
    // `gpt-6-astra` defaults to medium effort whatever the catalog says.
    let default_effort = if model["model"]
        .as_str()
        .is_some_and(|m| m.starts_with("gpt-6-astra"))
    {
        Some("medium")
    } else {
        model["defaultReasoningEffort"].as_str()
    };
    let efforts: Vec<OptionChoice> = model["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["reasoningEffort"].as_str())
        .map(|id| OptionChoice {
            id: id.to_string(),
            label: effort_label(id),
            is_default: (Some(id) == default_effort).then_some(true),
        })
        .collect();
    if !efforts.is_empty() {
        descriptors.push(OptionDescriptor::Select {
            id: "reasoningEffort".into(),
            label: "Reasoning".into(),
            current_value: efforts
                .iter()
                .find(|o| o.is_default == Some(true))
                .map(|o| o.id.clone()),
            options: efforts,
        });
    }

    let mut tiers: Vec<(String, String)> = model["serviceTiers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some((
                t["id"].as_str()?.to_string(),
                t["name"].as_str()?.to_string(),
            ))
        })
        .collect();
    if tiers.is_empty() {
        tiers = model["additionalSpeedTiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|id| {
                let name = if id == "fast" { "Fast" } else { id };
                (id.to_string(), name.to_string())
            })
            .collect();
    }
    if !tiers.is_empty() {
        let default_tier = model["defaultServiceTier"]
            .as_str()
            .filter(|d| tiers.iter().any(|(id, _)| id == d))
            .unwrap_or(DEFAULT_SERVICE_TIER);
        let mut options = vec![OptionChoice {
            id: DEFAULT_SERVICE_TIER.into(),
            label: "Standard".into(),
            is_default: (default_tier == DEFAULT_SERVICE_TIER).then_some(true),
        }];
        options.extend(tiers.iter().map(|(id, name)| OptionChoice {
            id: id.clone(),
            label: name.clone(),
            is_default: (default_tier == id).then_some(true),
        }));
        descriptors.push(OptionDescriptor::Select {
            id: "serviceTier".into(),
            label: "Service Tier".into(),
            options,
            current_value: Some(default_tier.to_string()),
        });
    }
    descriptors
}

fn effort_label(effort: &str) -> String {
    match effort {
        "none" => "None",
        "minimal" => "Minimal",
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        "ultra" => "Ultra",
        other => other,
    }
    .to_string()
}

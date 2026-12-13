//! The model list Claude reports in its `initialize` reply (`claudeReportedModels`,
//! `apps/server/src/provider/ClaudeModelCatalog.ts:178-241`).

use serde_json::Value;

use crate::models::{ModelCapabilities, OptionChoice, OptionDescriptor, ProviderModel};

fn effort_label(id: &str) -> String {
    match id {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        other => other,
    }
    .to_string()
}

/// `initialize.response.models[]` → catalog models. `default` is Claude Code's pointer at its
/// own default model, not a model, so it is skipped.
pub fn reported_models(initialize_response: &Value) -> Vec<ProviderModel> {
    initialize_response["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|info| {
            let slug = info["value"].as_str()?.trim();
            if slug.is_empty() || slug == "default" {
                return None;
            }
            let name = info["displayName"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(slug);
            let efforts: Vec<&str> = if info["supportsEffort"] == true {
                info["supportedEffortLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect()
            } else {
                Vec::new()
            };
            let option_descriptors = if efforts.is_empty() {
                Vec::new()
            } else {
                let mut options = vec![OptionChoice {
                    id: "default".into(),
                    label: "Default".into(),
                    is_default: Some(true),
                }];
                options.extend(efforts.iter().map(|id| OptionChoice {
                    id: id.to_string(),
                    label: effort_label(id),
                    is_default: None,
                }));
                vec![OptionDescriptor::Select {
                    id: "effort".into(),
                    label: "Reasoning".into(),
                    options,
                    current_value: None,
                }]
            };
            Some(ProviderModel {
                slug: slug.to_string(),
                name: name.to_string(),
                short_name: None,
                is_custom: false,
                is_legacy: None,
                is_default: None,
                supports_text_generation: None,
                capabilities: Some(ModelCapabilities { option_descriptors }),
            })
        })
        .collect()
}

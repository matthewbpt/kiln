//! Model catalog types: `ServerProviderModel` and option descriptors
//! (`packages/contracts/src/server.ts`, `model.ts`), plus the client's `ModelSelection`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModel {
    pub slug: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    pub is_custom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    pub capabilities: Option<ModelCapabilities>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    pub option_descriptors: Vec<OptionDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum OptionDescriptor {
    Select {
        id: String,
        label: String,
        options: Vec<OptionChoice>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_value: Option<String>,
    },
    Boolean {
        id: String,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_value: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChoice {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
}

/// `ModelSelection {model, options?: [{id, value}]}` (`modelSelection.ts`), without the
/// instance id, which the caller has already used to pick this adapter.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelSelection {
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub value: OptionValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Text(String),
    Flag(bool),
}

impl ModelSelection {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            options: Vec::new(),
        }
    }

    pub fn with_option(mut self, id: impl Into<String>, value: OptionValue) -> Self {
        self.options.push(ModelOption {
            id: id.into(),
            value,
        });
        self
    }

    pub fn text_option(&self, id: &str) -> Option<&str> {
        self.options
            .iter()
            .find_map(|o| match (&o.value, o.id == id) {
                (OptionValue::Text(v), true) => Some(v.as_str()),
                _ => None,
            })
    }

    pub fn flag_option(&self, id: &str) -> Option<bool> {
        self.options
            .iter()
            .find_map(|o| match (&o.value, o.id == id) {
                (OptionValue::Flag(v), true) => Some(*v),
                _ => None,
            })
    }
}

//! CodexMcpElicitation.ts: turn a tool's approval form into an MCP response.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::events::{ApprovalDecision, ApprovalOption};

pub(super) const METHOD: &str = "mcpServer/elicitation/request";

#[derive(Deserialize)]
struct Form {
    #[serde(default, deserialize_with = "form_properties")]
    properties: Vec<(String, Field)>,
    required: Option<Vec<String>>,
}

fn form_properties<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, Field)>, D::Error> {
    Map::deserialize(deserializer)?
        .into_iter()
        .map(|(key, value)| {
            serde_json::from_value(value)
                .map(|field| (key, field))
                .map_err(serde::de::Error::custom)
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Field {
    #[serde(rename = "type")]
    field_type: Option<String>,
    title: Option<String>,
    description: Option<String>,
    default: Option<Value>,
    #[serde(rename = "enum")]
    values: Option<Vec<String>>,
    enum_names: Option<Vec<String>>,
    one_of: Option<Vec<Choice>>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(rename = "const")]
    value: String,
    title: Option<String>,
}

impl Field {
    fn options(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        let one_of = self
            .one_of
            .iter()
            .flatten()
            .map(|choice| (choice.value.as_str(), choice.title.as_deref()));
        let names = self.enum_names.as_deref().unwrap_or_default();
        let enumerated = self
            .values
            .iter()
            .flatten()
            .enumerate()
            .map(|(index, value)| (value.as_str(), names.get(index).map(String::as_str)));
        one_of.chain(enumerated.filter(|_| self.one_of.is_none()))
    }

    fn is_persistence_flag(&self, key: &str) -> bool {
        self.field_type.as_deref() == Some("boolean")
            && (key.eq_ignore_ascii_case("persist")
                || [
                    Some(key),
                    self.title.as_deref(),
                    self.description.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|value| persistence(value).is_some()))
    }
}

fn persistence(value: &str) -> Option<&'static str> {
    let value = value.to_ascii_lowercase();
    if value.contains("session") {
        Some("session")
    } else if ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| value.contains(word))
    {
        Some("always")
    } else {
        None
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    app: Option<String>,
    app_name: Option<String>,
    #[serde(rename = "app_name")]
    snake_app_name: Option<String>,
    connector_name: Option<String>,
    #[serde(rename = "connector_name")]
    snake_connector_name: Option<String>,
    allow_persistent_approval: Option<bool>,
    persist: Option<Persist>,
    target: Option<Target>,
    #[serde(rename = "tool_params")]
    tool_params: Option<ToolParams>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Persist {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Target {
    app: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct ToolParams {
    app: Option<String>,
    app_name: Option<String>,
}

pub(super) struct Elicitation {
    form: Option<Form>,
}

impl Elicitation {
    pub fn parse(params: &Value) -> Option<Self> {
        if !matches!(
            params["mode"].as_str(),
            Some("form" | "openai/form" | "openaiForm")
        ) {
            return None;
        }
        let form = serde_json::from_value(params["requestedSchema"].clone()).ok();
        Some(Self { form })
    }

    pub fn response(&self, decision: ApprovalDecision) -> Value {
        let persist = match decision {
            ApprovalDecision::Decline => return json!({"action": "decline"}),
            ApprovalDecision::Cancel => return cancel(),
            ApprovalDecision::Accept => None,
            ApprovalDecision::AcceptForSession => Some("session"),
            ApprovalDecision::AcceptAlways => Some("always"),
        };
        let mut response = json!({"action": "accept"});
        if let Some(persist) = persist {
            response["_meta"] = json!({"persist": persist});
        }
        if let Some(form) = &self.form {
            let Some(content) = form.content(persist) else {
                return cancel();
            };
            response["content"] = Value::Object(content);
        }
        response
    }

    pub fn describe(&self, params: &Value) -> (String, Vec<ApprovalOption>) {
        static APP_NAME: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^Allow ChatGPT to use (.+?)\?$").expect("valid app name pattern")
        });
        let metadata: Metadata =
            serde_json::from_value(params["_meta"].clone()).unwrap_or_default();
        let target = metadata.target.as_ref();
        let tool = metadata.tool_params.as_ref();
        let app_name = [
            metadata.snake_app_name.as_deref(),
            metadata.app_name.as_deref(),
            metadata.app.as_deref(),
            target.and_then(|target| target.app.as_deref()),
            target.and_then(|target| target.name.as_deref()),
            tool.and_then(|tool| tool.app_name.as_deref()),
            tool.and_then(|tool| tool.app.as_deref()),
        ]
        .into_iter()
        .flatten()
        .next()
        .or_else(|| {
            APP_NAME
                .captures(params["message"].as_str()?)?
                .get(1)
                .map(|name| name.as_str())
        })
        .or(metadata.snake_connector_name.as_deref())
        .or(metadata.connector_name.as_deref())
        .or(params["serverName"].as_str())
        .unwrap_or_default();

        let mut labels = std::collections::HashMap::new();
        let persistence_values = match &metadata.persist {
            Some(Persist::One(value)) => std::slice::from_ref(value),
            Some(Persist::Many(values)) => values.as_slice(),
            None => &[],
        };
        for key in persistence_values
            .iter()
            .filter_map(|value| persistence(value))
        {
            labels.insert(key, "");
        }
        if metadata.allow_persistent_approval == Some(true) {
            labels.insert("always", "");
        }
        if let Some(form) = &self.form {
            for (key, field) in &form.properties {
                for (value, label) in field.options() {
                    if let Some(key) = persistence(value) {
                        labels.insert(key, label.unwrap_or_default());
                    }
                }
                if field.is_persistence_flag(key) {
                    labels.insert("always", field.title.as_deref().unwrap_or_default());
                }
            }
        }

        let option = |decision, label: &str| ApprovalOption {
            decision,
            label: label.to_owned(),
        };
        let mut options = vec![
            option(ApprovalDecision::Cancel, "Cancel"),
            option(ApprovalDecision::Decline, "Decline"),
        ];
        for (key, decision, fallback) in [
            (
                "session",
                ApprovalDecision::AcceptForSession,
                "Always allow this session",
            ),
            ("always", ApprovalDecision::AcceptAlways, "Always allow"),
        ] {
            if let Some(label) = labels.get(key)
                && self.response(decision)["action"] == "accept"
            {
                options.push(option(
                    decision,
                    if label.is_empty() { fallback } else { label },
                ));
            }
        }
        options.push(option(ApprovalDecision::Accept, "Approve"));
        (app_name.to_owned(), options)
    }
}

impl Form {
    fn content(&self, persist: Option<&str>) -> Option<Map<String, Value>> {
        static ALLOW_ONCE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)^(?:once|accept|approve|allow)(?:[_\s-]*(?:once(?:[_\s-]*only)?|this[_\s-]*time))?$")
                .expect("valid approval option pattern")
        });
        let mut content = Map::new();
        for (key, field) in &self.properties {
            let chosen = field.options().find(|(value, _)| match persist {
                Some(persist) => persistence(value) == Some(persist),
                None => ALLOW_ONCE.is_match(value.trim()),
            });
            let value = if let Some((value, _)) = chosen {
                Some(json!(value))
            } else if field.is_persistence_flag(key) {
                Some(json!(persist == Some("always")))
            } else {
                field.default.clone()
            };
            if let Some(value) = value {
                content.insert(key.clone(), value);
            }
        }
        self.required
            .iter()
            .flatten()
            .all(|key| content.contains_key(key))
            .then_some(content)
    }
}

pub(super) fn cancel() -> Value {
    json!({"action": "cancel"})
}

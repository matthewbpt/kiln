//! CodexMcpElicitation.ts: turn a tool's approval form into an MCP response.

use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub(super) const METHOD: &str = "mcpServer/elicitation/request";

#[derive(Deserialize)]
struct Form {
    #[serde(default)]
    properties: Map<String, Value>,
    required: Option<Vec<String>>,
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
    one_of: Option<Vec<Choice>>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(rename = "const")]
    value: String,
}

impl Field {
    fn values(&self) -> impl Iterator<Item = &str> {
        let one_of = self
            .one_of
            .iter()
            .flatten()
            .map(|choice| choice.value.as_str());
        let enumerated = self.values.iter().flatten().map(String::as_str);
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

/// Returns the accept response if the requested form can be filled from the approval alone.
pub(super) fn accept(params: &Value) -> Option<Value> {
    static ALLOW_ONCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:once|accept|approve|allow)(?:[_\s-]*(?:once(?:[_\s-]*only)?|this[_\s-]*time))?$")
            .expect("valid approval option pattern")
    });
    if !matches!(
        params["mode"].as_str(),
        Some("form" | "openai/form" | "openaiForm")
    ) {
        return None;
    }
    let Ok(form) = serde_json::from_value::<Form>(params["requestedSchema"].clone()) else {
        return Some(json!({"action": "accept"}));
    };
    let fields = form
        .properties
        .into_iter()
        .map(|(key, value)| serde_json::from_value::<Field>(value).map(|field| (key, field)))
        .collect::<Result<Vec<_>, _>>();
    let Ok(fields) = fields else {
        return Some(json!({"action": "accept"}));
    };
    let mut content = Map::new();
    for (key, field) in fields {
        let value = if let Some(value) = field
            .values()
            .find(|value| ALLOW_ONCE.is_match(value.trim()))
        {
            Some(json!(value))
        } else if field.is_persistence_flag(&key) {
            Some(json!(false))
        } else {
            field.default.clone()
        };
        if let Some(value) = value {
            content.insert(key, value);
        }
    }
    if form
        .required
        .iter()
        .flatten()
        .any(|key| !content.contains_key(key))
    {
        return None;
    }
    Some(json!({"action": "accept", "content": content}))
}

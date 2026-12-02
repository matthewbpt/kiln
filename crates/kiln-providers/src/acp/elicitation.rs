//! ACP `elicitation/create` forms as T3 user-input questions (`elicitationForm.ts`).
//!
//! A form's JSON-schema properties become questions; the user's answers are typed back as
//! the schema declares them. Unaskable forms (unsupported field types) are declined.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::events::{UserInputOption, UserInputQuestion};

#[derive(Debug, Clone)]
enum Field {
    Text,
    Number {
        integer: bool,
    },
    Boolean,
    Choice {
        values: HashSet<String>,
    },
    MultiChoice {
        values: HashSet<String>,
        min: usize,
        max: usize,
    },
}

/// A parsed form: the questions to ask and how to turn answers into response content.
#[derive(Debug, Clone)]
pub struct ElicitationForm {
    pub questions: Vec<UserInputQuestion>,
    fields: Vec<(String, Field)>,
    required: HashSet<String>,
    /// optional single choice id → its `<id>__other` / `<id>_other` free-text companion.
    companions: HashMap<String, String>,
    folded: HashSet<String>,
    allow_other: bool,
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(String::from)
}

fn option(label: String, description: String, value: String) -> UserInputOption {
    UserInputOption {
        label,
        description,
        value: Some(value),
        preview: None,
    }
}

fn enum_options(entries: &Value) -> Option<Vec<UserInputOption>> {
    let entries = entries.as_array().filter(|e| !e.is_empty())?;
    let values: Vec<&str> = entries.iter().map(Value::as_str).collect::<Option<_>>()?;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for value in &values {
        *counts.entry(value.trim()).or_default() += 1;
    }
    let label_of = |value: &str, quote_all: bool| {
        let plain = value.trim();
        if !quote_all && !plain.is_empty() && counts[plain] == 1 {
            plain.to_string()
        } else {
            Value::String(value.to_string()).to_string()
        }
    };
    let build = |quote_all: bool| -> Vec<UserInputOption> {
        values
            .iter()
            .map(|value| {
                let label = label_of(value, quote_all);
                option(label.clone(), label, value.to_string())
            })
            .collect()
    };
    let options = build(false);
    // A quoted fallback can collide with a literal label; quote every value in that case.
    let distinct: HashSet<&String> = options.iter().map(|o| &o.label).collect();
    if distinct.len() == options.len() {
        Some(options)
    } else {
        Some(build(true))
    }
}

/// Titled entries (`oneOf` on strings, `anyOf` on array items) carry a title for their `const`.
fn titled_options(entries: &Value) -> Option<Vec<UserInputOption>> {
    let entries = entries.as_array().filter(|e| !e.is_empty())?;
    entries
        .iter()
        .map(|entry| {
            let value = entry["const"].as_str()?;
            let label = text(&entry["title"]).or_else(|| text(&entry["const"]))?;
            let description = text(&entry["description"]).unwrap_or_else(|| label.clone());
            Some(option(label, description, value.to_string()))
        })
        .collect()
}

fn option_value(option: &UserInputOption) -> String {
    option.value.clone().unwrap_or_else(|| option.label.clone())
}

fn parse_field(property: &Value) -> Option<(Field, Vec<UserInputOption>)> {
    match property["type"].as_str()? {
        "string" => {
            let enum_ = property.get("enum").filter(|v| !v.is_null());
            let one_of = property.get("oneOf").filter(|v| !v.is_null());
            if enum_.is_none() && one_of.is_none() {
                return Some((Field::Text, Vec::new()));
            }
            let options = if one_of.is_some() {
                titled_options(&property["oneOf"])?
            } else {
                enum_options(&property["enum"])?
            };
            let values = options.iter().map(option_value).collect();
            Some((Field::Choice { values }, options))
        }
        "array" => {
            let items = &property["items"];
            let options = if items["type"] == "string" {
                enum_options(&items["enum"])?
            } else if items.is_object() && items.get("type").is_none() {
                titled_options(&items["anyOf"])?
            } else {
                return None;
            };
            let values: HashSet<String> = options.iter().map(option_value).collect();
            let min = property["minItems"].as_u64().unwrap_or(0) as usize;
            let max = property["maxItems"]
                .as_u64()
                .map(|m| m as usize)
                .unwrap_or(usize::MAX);
            // Empty-only questions carry no choice worth asking.
            if max == 0 || min > max || min > values.len() {
                return None;
            }
            Some((Field::MultiChoice { values, min, max }, options))
        }
        "boolean" => Some((
            Field::Boolean,
            vec![
                option("true".into(), "Yes".into(), "true".into()),
                option("false".into(), "No".into(), "false".into()),
            ],
        )),
        kind @ ("number" | "integer") => Some((
            Field::Number {
                integer: kind == "integer",
            },
            Vec::new(),
        )),
        _ => None,
    }
}

fn typed_answer(field: &Field, answer: &Value) -> Option<Value> {
    match field {
        Field::Text => answer.is_string().then(|| answer.clone()),
        Field::Boolean => match answer {
            Value::Bool(_) => Some(answer.clone()),
            Value::String(s) if s == "true" => Some(Value::Bool(true)),
            Value::String(s) if s == "false" => Some(Value::Bool(false)),
            _ => None,
        },
        Field::Number { integer } => {
            let parsed = match answer {
                Value::Number(n) => n.as_f64(),
                Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
                _ => None,
            }
            .filter(|n| n.is_finite())?;
            if *integer && parsed.fract() != 0.0 {
                return None;
            }
            if *integer {
                Some(Value::from(parsed as i64))
            } else {
                serde_json::Number::from_f64(parsed).map(Value::Number)
            }
        }
        Field::Choice { values } => answer
            .as_str()
            .filter(|s| values.contains(*s))
            .map(|_| answer.clone()),
        Field::MultiChoice { values, min, max } => {
            let answers = answer.as_array()?;
            let mut selected: Vec<String> = Vec::new();
            for entry in answers {
                if let Some(entry) = entry.as_str()
                    && values.contains(entry)
                    && !selected.iter().any(|s| s == entry)
                {
                    selected.push(entry.to_string());
                }
            }
            // `[]` is an explicit empty selection, but only unknown options is not one.
            if selected.is_empty() && !answers.is_empty() {
                return None;
            }
            (selected.len() >= *min && selected.len() <= *max)
                .then(|| Value::Array(selected.into_iter().map(Value::String).collect()))
        }
    }
}

impl ElicitationForm {
    /// Declines unaskable forms (`None`); validates types and selection counts, leaving
    /// other constraints to the agent. `allow_other` lets single choices take typed text.
    pub fn parse(requested_schema: &Value, message: &str, allow_other: bool) -> Option<Self> {
        let schema = requested_schema.as_object()?;
        let required: HashSet<String> = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let mut fields: Vec<(String, Field)> = Vec::new();
        let mut parsed: Vec<(String, Value, Vec<UserInputOption>)> = Vec::new();
        for (id, property) in schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let (field, options) = parse_field(property)?;
            // Question ids must survive a trim to round-trip answers.
            if id.trim() != id || id.is_empty() {
                return None;
            }
            fields.push((id.clone(), field));
            parsed.push((id.clone(), property.clone(), options));
        }
        let kind_of = |id: &str| fields.iter().find(|(i, _)| i == id).map(|(_, f)| f);
        let mut companions = HashMap::new();
        for (id, field) in &fields {
            if !matches!(field, Field::Choice { .. }) || required.contains(id) {
                continue;
            }
            let companion = [format!("{id}__other"), format!("{id}_other")]
                .into_iter()
                .find(|c| matches!(kind_of(c), Some(Field::Text)) && !required.contains(c));
            if let Some(companion) = companion {
                companions.insert(id.clone(), companion);
            }
        }
        let folded: HashSet<String> = companions.values().cloned().collect();
        let mut questions = Vec::new();
        for (id, property, options) in parsed {
            if folded.contains(&id) {
                continue;
            }
            let field = kind_of(&id).expect("parsed field").clone();
            let is_free = matches!(field, Field::Text | Field::Number { .. })
                || companions.contains_key(&id)
                || (allow_other && matches!(field, Field::Choice { .. }));
            let is_multi = matches!(field, Field::MultiChoice { .. });
            questions.push(UserInputQuestion {
                header: text(&property["title"])
                    .unwrap_or_else(|| format!("Question {}", questions.len() + 1)),
                question: text(&property["description"]).unwrap_or_else(|| message.to_string()),
                options,
                allow_custom_answer: (!is_free).then_some(false),
                multi_select: is_multi,
                // An empty selection answers "none" unless the schema demands a choice.
                required: match &field {
                    Field::MultiChoice { min, .. } if *min > 0 && required.contains(&id) => {
                        Some(true)
                    }
                    Field::MultiChoice { .. } => None,
                    _ if !required.contains(&id) => Some(false),
                    _ => None,
                },
                id,
            });
        }
        Some(Self {
            questions,
            fields,
            required,
            companions,
            folded,
            allow_other,
        })
    }

    /// Types answers as the schema declares them. Unknown keys and options are dropped, as
    /// is an answer that does not fit its field. `None` when a required field has no valid
    /// answer.
    pub fn content(&self, answers: &Map<String, Value>) -> Option<Map<String, Value>> {
        let mut content = Map::new();
        for (id, field) in &self.fields {
            if self.folded.contains(id) {
                continue;
            }
            let answer = answers.get(id);
            let typed = answer.and_then(|a| typed_answer(field, a));
            let companion = self.companions.get(id);
            if let Some(typed) = typed {
                content.insert(id.clone(), typed);
            } else if let (true, Field::Choice { .. }, Some(Value::String(s))) =
                (self.allow_other, field, answer)
                && !s.trim().is_empty()
            {
                content.insert(id.clone(), Value::String(s.clone()));
            } else if let (Some(companion), Some(Value::String(s))) = (companion, answer) {
                content.insert(companion.clone(), Value::String(s.clone()));
            } else if self.required.contains(id) {
                return None;
            }
        }
        Some(content)
    }

    /// The `elicitation/create` response for the user's answers.
    pub fn respond(&self, answers: Option<&Map<String, Value>>) -> Value {
        match answers.and_then(|a| self.content(a)) {
            Some(content) => serde_json::json!({"action": "accept", "content": content}),
            None => serde_json::json!({"action": "cancel"}),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_titled_multi_select_keeps_values_and_drops_unknown_answers() {
        let schema = json!({"type": "object", "properties": {"fixture_areas": {
            "type": "array", "title": "Areas", "description": "Which areas should this fixture cover?",
            "minItems": 1, "items": {"anyOf": [
                {"const": "schemas", "title": "Strict schemas", "description": "Typed wire shapes"},
                {"const": "ui", "title": "UI flexibility"}, {"const": "docs", "title": "Docs"}]}}},
            "required": ["fixture_areas"]});
        let form = ElicitationForm::parse(&schema, "Choose the fixture areas.", false).unwrap();
        let question = &form.questions[0];
        assert_eq!(
            (
                question.id.as_str(),
                question.header.as_str(),
                question.multi_select
            ),
            ("fixture_areas", "Areas", true)
        );
        assert_eq!(question.required, Some(true));
        assert_eq!(question.allow_custom_answer, Some(false));
        assert_eq!(question.options[1].label, "UI flexibility");
        assert_eq!(question.options[1].description, "UI flexibility");
        assert_eq!(question.options[1].value.as_deref(), Some("ui"));
        let answers = json!({"fixture_areas": ["ui", "unknown", "schemas"]});
        assert_eq!(
            form.respond(answers.as_object()),
            json!({"action": "accept", "content": {"fixture_areas": ["ui", "schemas"]}})
        );
        // Required and unanswered: the form is cancelled.
        assert_eq!(form.respond(Some(&Map::new())), json!({"action": "cancel"}));
        assert_eq!(form.respond(None), json!({"action": "cancel"}));
    }

    #[test]
    fn an_enum_becomes_a_single_choice_and_unsupported_fields_decline_the_form() {
        let schema = json!({"type": "object", "properties": {"pick": {
            "type": "string", "title": "Fixture", "enum": ["Strict (Recommended)", "Flexible"]}},
            "required": ["pick"]});
        let form = ElicitationForm::parse(&schema, "msg", false).unwrap();
        assert_eq!(form.questions[0].question, "msg");
        assert_eq!(form.questions[0].options[0].label, "Strict (Recommended)");
        assert_eq!(form.questions[0].required, None);
        let answers = json!({"pick": "Flexible"});
        assert_eq!(
            form.respond(answers.as_object()),
            json!({"action": "accept", "content": {"pick": "Flexible"}})
        );
        let nested = json!({"type": "object", "properties": {"x": {"type": "object"}}});
        assert!(ElicitationForm::parse(&nested, "m", false).is_none());
    }
}

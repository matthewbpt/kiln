//! `t3_thread_configure`'s `modelSelection`. T3 accepts more than the advertised schema says (an
//! options array, `provider` for `instanceId`), so it is checked here in Effect's wording and
//! decoded by `ModelSelection` itself (`modelSelection.ts`, `model.ts`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

const MAX_INSTANCE_ID: usize = 64;

/// Drops the `null`s that mean "not given" and checks `modelSelection`. Returns what the
/// advertised schema should check: the other arguments.
pub(crate) fn validation_input(args: &mut Map<String, Value>) -> Result<Value, String> {
    args.retain(|_, value| !value.is_null());
    if let Some(selection) = args.get("modelSelection") {
        check(selection)?;
    }
    let mut rest = args.clone();
    rest.remove("modelSelection");
    Ok(Value::Object(rest))
}

fn at(message: &str, path: &str) -> String {
    format!("{message}\n  at [\"modelSelection\"]{path}")
}

fn check(selection: &Value) -> Result<(), String> {
    static SLUG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9_-]*$").unwrap());
    let Some(selection) = selection.as_object() else {
        return Err(at("Expected object | null", ""));
    };
    let Some(model) = selection.get("model") else {
        return Err(at("Missing key", "[\"model\"]"));
    };
    let instance = selection
        .get("instanceId")
        .or_else(|| selection.get("provider").filter(|p| p.is_string()));
    let path = "[\"instanceId\"]";
    let instance = text(instance.unwrap_or(&Value::Null), path)?;
    if instance.len() > MAX_INSTANCE_ID {
        return Err(at(
            &format!("Expected a value with a length of at most {MAX_INSTANCE_ID}"),
            path,
        ));
    }
    if !SLUG.is_match(instance) {
        return Err(at(
            &format!("Expected a string matching the RegExp {}", SLUG.as_str()),
            path,
        ));
    }
    text(model, "[\"model\"]")?;
    match selection.get("options") {
        None | Some(Value::Null | Value::Object(_)) => Ok(()),
        Some(Value::Array(options)) => options.iter().enumerate().try_for_each(check_option),
        Some(_) => Err(at("Expected array | object | null | null", "[\"options\"]")),
    }
}

fn check_option((index, option): (usize, &Value)) -> Result<(), String> {
    let path = format!("[\"options\"][{index}]");
    let Some(option) = option.as_object() else {
        return Err(at("Expected object", &path));
    };
    let field = |name: &str| {
        let path = format!("{path}[\"{name}\"]");
        match option.get(name) {
            Some(value) => Ok((value, path)),
            None => Err(at("Missing key", &path)),
        }
    };
    let (id, id_path) = field("id")?;
    text(id, &id_path)?;
    let (value, value_path) = field("value")?;
    match value {
        Value::Bool(_) => Ok(()),
        Value::String(_) => text(value, &value_path).map(|_| ()),
        _ => Err(at("Expected string | boolean", &value_path)),
    }
}

/// `TrimmedNonEmptyString`: the trimmed text.
fn text<'a>(value: &'a Value, path: &str) -> Result<&'a str, String> {
    let Some(text) = value.as_str() else {
        return Err(at("Expected string", path));
    };
    match text.trim() {
        "" => Err(at("Expected a non-blank string", path)),
        text => Ok(text),
    }
}

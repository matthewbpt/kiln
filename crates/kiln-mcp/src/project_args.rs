//! Runtime checks lost when Effect flattens the advertised project tool schemas.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

const NULLABLE: &[&str] = &[
    "defaultModelSelection",
    "projectIcon",
    "faviconPath",
    "defaultThreadEnvMode",
];

/// Optional Effect fields decode null as omission, except explicit clear operations.
pub(crate) fn validation_input(
    tool: &str,
    schema: &Value,
    args: &mut Map<String, Value>,
) -> Result<Value, String> {
    if tool == "t3_project_delete" && args.get("force").is_some_and(|value| !value.is_boolean()) {
        return Err("Expected boolean\n  at [\"force\"]".into());
    }
    let required = schema["required"].as_array();
    args.retain(|key, value| {
        !value.is_null()
            || NULLABLE.contains(&key.as_str())
            || required.is_some_and(|keys| keys.iter().any(|field| field == key))
    });
    let mut validated = args.clone();
    validated.retain(|key, value| !value.is_null() || !NULLABLE.contains(&key.as_str()));
    Ok(Value::Object(validated))
}

fn at(message: &str, path: &str) -> String {
    format!("{message}\n  at {path}")
}

fn trimmed(value: &mut Value, path: &str) -> Result<(), String> {
    let Some(text) = value.as_str() else {
        return Err(at("Expected string", path));
    };
    let text = text.trim();
    if text.is_empty() {
        return Err(at("Expected a non-blank string", path));
    }
    *value = Value::String(text.to_owned());
    Ok(())
}

fn checked_text(
    value: &Value,
    path: &str,
    max: usize,
    pattern: Option<&Regex>,
) -> Result<(), String> {
    let text = value.as_str().unwrap_or_default();
    if text.encode_utf16().count() > max {
        return Err(at(
            &format!("Expected a value with a length of at most {max}"),
            path,
        ));
    }
    if let Some(pattern) = pattern
        && !pattern.is_match(text)
    {
        return Err(at(
            &format!("Expected a string matching the RegExp {}", pattern.as_str()),
            path,
        ));
    }
    Ok(())
}

pub(crate) fn decode(args: &mut Map<String, Value>) -> Result<(), String> {
    static PROVIDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]*$").unwrap());
    for (field, value) in args.iter_mut() {
        if value.is_string() && field != "protocol" && field != "defaultThreadEnvMode" {
            let path = format!("[\"{field}\"]");
            trimmed(value, &path)?;
            if field == "provider" {
                checked_text(value, &path, 64, Some(&PROVIDER))?;
            }
        }
    }

    if let Some(icon) = args.get_mut("projectIcon").and_then(Value::as_object_mut) {
        decode_icon(icon)?;
    }
    if let Some(model) = args
        .get_mut("defaultModelSelection")
        .and_then(Value::as_object_mut)
    {
        for field in ["model", "instanceId", "provider"] {
            if let Some(value) = model.get_mut(field).filter(|value| !value.is_null()) {
                trimmed(value, &format!("[\"defaultModelSelection\"][\"{field}\"]"))?;
            }
        }
        if !["instanceId", "provider"]
            .iter()
            .any(|key| model.get(*key).is_some_and(Value::is_string))
        {
            return Err(at(
                "Expected string",
                "[\"defaultModelSelection\"][\"instanceId\"]",
            ));
        }
    }
    for (field, names) in [
        ("scripts", &["id", "name", "command"][..]),
        ("trackedFolders", &["path", "name"][..]),
    ] {
        if let Some(rows) = args.get_mut(field).and_then(Value::as_array_mut) {
            for (index, row) in rows.iter_mut().enumerate() {
                for &name in names {
                    let path = format!("[\"{field}\"][{index}][\"{name}\"]");
                    trimmed(&mut row[name], &path)?;
                    if field == "trackedFolders" && name == "name" {
                        checked_text(&row[name], &path, 128, None)?;
                    }
                }
                if field == "trackedFolders" {
                    // The marker is reserved for folders found by the server.
                    row.as_object_mut()
                        .expect("validated object")
                        .remove("discovered");
                }
            }
        }
    }
    Ok(())
}

fn decode_icon(icon: &mut Map<String, Value>) -> Result<(), String> {
    static LUCIDE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").unwrap());
    static MONOGRAM: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}][\p{L}\p{N}\p{M}\u200c\u200d]*$").unwrap());
    let (field, max, pattern, needs_color) = match icon.get("kind").and_then(Value::as_str) {
        Some("lucide") => ("name", 64, Some(&*LUCIDE), true),
        Some("emoji") => ("emoji", 32, None, false),
        Some("monogram") => ("text", 32, Some(&*MONOGRAM), true),
        _ => return Ok(()), // The advertised schema checks the discriminator.
    };
    let path = format!("[\"projectIcon\"][\"{field}\"]");
    let value = icon
        .get_mut(field)
        .ok_or_else(|| at("Missing key", &path))?;
    trimmed(value, &path)?;
    checked_text(value, &path, max, pattern)?;
    if needs_color && !icon.contains_key("color") {
        return Err(at("Missing key", "[\"projectIcon\"][\"color\"]"));
    }
    icon.retain(|key, _| key == "kind" || key == field || (key == "color" && needs_color));
    Ok(())
}

//! `t3_thread_transfer`'s `sourcePoint` and `title`. T3 advertises `sourcePoint` flattened but
//! still decodes the union behind it, so it is checked here in Effect's wording.

use serde_json::{Map, Value};

const UNION: &str = r#"Expected { readonly "type": "latest_stable", ... } | { readonly "type": "run", ... } | { readonly "type": "checkpoint", ... }"#;

/// Checks `sourcePoint` and `title`. Returns what the advertised schema should check: the other
/// arguments, or all of them when `sourcePoint` is absent.
pub(crate) fn validation_input(args: &mut Map<String, Value>) -> Result<Value, String> {
    if let Some(point) = args.get("sourcePoint") {
        check_source_point(point)?;
    }
    if let Some(title) = args.get("title").and_then(Value::as_str)
        && title.trim().is_empty()
    {
        return Err("Expected a non-blank string\n  at [\"title\"]".to_owned());
    }
    let mut rest = args.clone();
    rest.remove("sourcePoint");
    Ok(Value::Object(rest))
}

fn check_source_point(point: &Value) -> Result<(), String> {
    let id = match point.get("type").and_then(Value::as_str) {
        Some("latest_stable") => return Ok(()),
        Some("run") => "runId",
        Some("checkpoint") => "checkpointId",
        _ => return Err(format!("{UNION}\n  at [\"sourcePoint\"]")),
    };
    let at = |message: &str| Err(format!("{message}\n  at [\"sourcePoint\"][\"{id}\"]"));
    match point.get(id) {
        None => at("Missing key"),
        Some(Value::String(value)) if value.trim().is_empty() => at("Expected a non-blank string"),
        Some(Value::String(_)) => Ok(()),
        Some(_) => at("Expected string"),
    }
}

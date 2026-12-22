//! Argument violations in Effect Schema's wording, which is what `tools/call` answers with
//! (`Missing key`, `Expected "a" | "b"`, ...). Each violation is followed by `  at [path]`.

use jsonschema::error::ValidationErrorKind;
use jsonschema::{ValidationError, Validator};
use serde_json::Value;

/// All violations of `arguments`, one per entry, or `None` when they are valid.
/// `nullable` names the top-level arguments where `null` is a value, which upstream words twice.
pub(crate) fn describe(
    validator: &Validator,
    schema: &Value,
    arguments: &Value,
    nullable: &[&str],
) -> Option<String> {
    let mut described: Vec<(usize, String)> = validator
        .iter_errors(arguments)
        .map(|error| one(schema, &error, nullable))
        .collect();
    // Violations come in the order the schema declares its properties.
    described.sort_by_key(|(position, _)| *position);
    (!described.is_empty()).then(|| {
        described
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join("\n")
    })
}

fn one(schema: &Value, error: &ValidationError<'_>, nullable: &[&str]) -> (usize, String) {
    let mut path: Vec<String> = error
        .instance_path()
        .to_string()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect();
    let node = node_at(schema, &path);
    let message = match error.kind() {
        ValidationErrorKind::Required { property } => {
            path.push(property.as_str().unwrap_or_default().to_owned());
            "Missing key".to_owned()
        }
        ValidationErrorKind::Enum { options } => format!(
            "Expected {}",
            options
                .as_array()
                .map(|options| options.iter().map(Value::to_string).collect::<Vec<_>>())
                .unwrap_or_default()
                .join(" | ")
        ),
        ValidationErrorKind::MinItems { limit } | ValidationErrorKind::MinLength { limit } => {
            format!("Expected a value with a length of at least {limit}")
        }
        ValidationErrorKind::MaxItems { limit } | ValidationErrorKind::MaxLength { limit } => {
            format!("Expected a value with a length of at most {limit}")
        }
        // `Schema.Int.check(isBetween(...))`.
        ValidationErrorKind::Minimum { .. } | ValidationErrorKind::Maximum { .. }
            if node.is_some_and(|n| n["minimum"].is_number() && n["maximum"].is_number()) =>
        {
            let node = node.expect("checked");
            format!(
                "Expected a value between {} and {}",
                node["minimum"], node["maximum"]
            )
        }
        ValidationErrorKind::Minimum { limit } if node.is_some_and(|n| n["maximum"].is_null()) => {
            format!("Expected a value greater than or equal to {limit}")
        }
        ValidationErrorKind::Type { .. }
            if node.is_some_and(|n| n["type"] == "integer") && error.instance().is_number() =>
        {
            "Expected an integer".to_owned()
        }
        ValidationErrorKind::Type { .. } => {
            let expected = match node.and_then(|node| node["type"].as_str()) {
                Some("integer") => "number",
                Some(kind) => kind,
                None => "value",
            };
            // Optional fields also accept an explicit `null`.
            if path.len() == 1 && nullable.contains(&path[0].as_str()) {
                format!("Expected {expected} | null | null")
            } else if is_optional(schema, &path) {
                format!("Expected {expected} | null")
            } else {
                format!("Expected {expected}")
            }
        }
        _ => error.to_string(),
    };
    let position = path
        .first()
        .and_then(|first| {
            schema["properties"]
                .as_object()
                .and_then(|properties| properties.keys().position(|key| key == first))
        })
        .unwrap_or(0);
    if path.is_empty() {
        return (position, message);
    }
    let location: String = path
        .iter()
        .map(|segment| match segment.parse::<usize>() {
            Ok(index) => format!("[{index}]"),
            Err(_) => format!("[\"{segment}\"]"),
        })
        .collect();
    (position, format!("{message}\n  at {location}"))
}

fn node_at<'a>(schema: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(schema, |node, segment| {
        node["properties"]
            .get(segment)
            .or_else(|| segment.parse::<usize>().ok().map(|_| &node["items"]))
    })
}

/// The last segment names a property its parent does not require.
fn is_optional(schema: &Value, path: &[String]) -> bool {
    let Some((last, parent)) = path.split_last() else {
        return false;
    };
    if last.parse::<usize>().is_ok() {
        return false;
    }
    node_at(schema, parent).is_some_and(|parent| {
        !parent["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|name| name == last.as_str()))
    })
}

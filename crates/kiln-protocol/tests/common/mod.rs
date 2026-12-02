//! Fixture loading and JSON round-trip assertions shared by the wire tests.

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

pub fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Decodes `json` as `T`, re-encodes it, and requires the result to equal `json` exactly.
pub fn round_trip<T: Serialize + DeserializeOwned>(json: &Value) -> T {
    let decoded: T = serde_json::from_value(json.clone())
        .unwrap_or_else(|e| panic!("decode failed: {e}\n{}", preview(json)));
    let encoded = serde_json::to_value(&decoded).expect("encode");
    if let Some(diff) = first_difference(json, &encoded, "$") {
        panic!("re-encoded JSON differs at {diff}\n{}", preview(json));
    }
    decoded
}

fn preview(json: &Value) -> String {
    let text = json.to_string();
    text.chars().take(600).collect()
}

fn first_difference(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for (key, value) in e {
                let path = format!("{path}.{key}");
                match a.get(key) {
                    None => return Some(format!("{path}: missing, expected {value}")),
                    Some(other) => {
                        if let Some(diff) = first_difference(value, other, &path) {
                            return Some(diff);
                        }
                    }
                }
            }
            a.iter()
                .find(|(key, _)| !e.contains_key(*key))
                .map(|(key, value)| format!("{path}.{key}: unexpected {value}"))
        }
        (Value::Array(e), Value::Array(a)) if e.len() == a.len() => e
            .iter()
            .zip(a)
            .enumerate()
            .find_map(|(i, (e, a))| first_difference(e, a, &format!("{path}[{i}]"))),
        _ if expected == actual => None,
        _ => Some(format!("{path}: expected {expected}, got {actual}")),
    }
}

//! Serde helpers for the optional/nullable distinctions of Effect Schema.
//!
//! - `Schema.optional(X)`: the key may be absent. `Option<X>` with `default` and
//!   `skip_serializing_if = "Option::is_none"`.
//! - `Schema.NullOr(X)`: the key is present and may be `null`. Plain `Option<X>`.
//! - `Schema.optional(Schema.NullOr(X))`: absent, `null` or a value. `Option<Option<X>>` with
//!   [`double_option`].

/// Keeps "absent" (`None`) apart from "present and null" (`Some(None)`).
///
/// Use with `#[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]`.
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S, T>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        match value {
            Some(inner) => inner.serialize(serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

/// `StoredThreadTags`: tags read back from storage are lenient, so a malformed list reads as
/// empty instead of failing the whole thread.
pub mod lenient_tags {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(Some(serde_json::from_value(value).unwrap_or_default()))
    }
}

/// An optional `Schema.Finite`: JSON has one number type, and JavaScript writes `1` for 1.0, so a
/// whole value goes out as an integer.
pub mod finite_option {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            None => serializer.serialize_none(),
            Some(value) if value.fract() == 0.0 && value.abs() < 9.0e15 => {
                serializer.serialize_i64(*value as i64)
            }
            Some(value) => serializer.serialize_f64(*value),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<f64>, D::Error> {
        Option::<f64>::deserialize(deserializer)
    }
}

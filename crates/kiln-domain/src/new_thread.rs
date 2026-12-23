//! What a new thread starts with when nobody says, shared by the desktop's new-thread page and
//! the server's Telegram `/new`.

use serde_json::Value;

/// Whether a `ServerProvider`, as `ServerConfig.providers` lists it, can start new work.
pub fn provider_usable(provider: &Value) -> bool {
    let flag = |key: &str| provider.get(key).and_then(Value::as_bool).unwrap_or(true);
    let text = |key: &str| provider.get(key).and_then(Value::as_str);
    flag("enabled")
        && flag("installed")
        && !matches!(text("status"), Some("error" | "disabled"))
        && text("availability") != Some("unavailable")
}

/// The provider a new thread runs on: the first usable one that has models, else the first
/// that has any.
pub fn default_provider<T>(
    providers: &[T],
    has_models: impl Fn(&T) -> bool,
    usable: impl Fn(&T) -> bool,
) -> Option<&T> {
    let with_models = || providers.iter().filter(|p| has_models(p));
    with_models()
        .find(|p| usable(p))
        .or_else(|| with_models().next())
}

/// A provider's default model, else its first.
pub fn default_model<T>(models: &[T], is_default: impl Fn(&T) -> bool) -> Option<&T> {
    models.iter().find(|m| is_default(m)).or(models.first())
}

/// The ref a new worktree starts from unless told otherwise: the default branch, else the
/// current one.
pub fn default_base<T>(
    refs: &[T],
    is_default: impl Fn(&T) -> bool,
    is_current: impl Fn(&T) -> bool,
) -> Option<&T> {
    refs.iter()
        .find(|r| is_default(r))
        .or_else(|| refs.iter().find(|r| is_current(r)))
}

//! Pasted OAuth callback addresses, shared by the providers that take them.

use url::Url;

/// A URL copied from an address bar, which can hide its scheme (`pastedUrl`): `scheme` is the
/// one to assume then. `None` if it isn't a URL.
pub(crate) fn pasted_url(value: &str, scheme: &str) -> Option<Url> {
    let pasted = value.trim();
    let has_scheme = pasted.split_once("://").is_some_and(|(scheme, _)| {
        let mut chars = scheme.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    let full = if has_scheme {
        pasted.to_owned()
    } else {
        format!("{scheme}://{pasted}")
    };
    Url::parse(&full).ok()
}

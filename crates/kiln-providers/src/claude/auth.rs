//! The sign-in Claude reports in its `initialize` reply (`account`), as T3's `ClaudeProvider.ts`
//! reads it (`claudeAuthStatus`, `claudeAuthMetadata`): `ServerProviderAuth`.

use serde_json::{Value, json};

fn field<'a>(account: &'a Value, key: &str) -> Option<&'a str> {
    account[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn squash(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_' && *c != '-')
        .collect()
}

fn title_case(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c == '_' || c == '-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `claudeSubscriptionLabel`.
fn subscription_label(subscription: &str) -> String {
    match squash(subscription).as_str() {
        "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
            "Max".into()
        }
        "claudemax20xsubscription" | "max20" => "Ultra".into(),
        "claudeenterprisesubscription" | "enterprise" => "Enterprise".into(),
        "claudeteamsubscription" | "team" => "Team".into(),
        "claudeprosubscription" | "pro" => "Pro".into(),
        "claudefreesubscription" | "free" => "Free".into(),
        _ => title_case(subscription),
    }
}

/// `formatClaudeSubscriptionAuthLabel`.
fn subscription_auth_label(subscription: &str) -> String {
    let label = subscription_label(subscription);
    let squashed = squash(&label);
    match (
        squashed.starts_with("claude"),
        squashed.ends_with("subscription"),
    ) {
        (true, true) => label,
        (true, false) => format!("{label} Subscription"),
        (false, true) => format!("Claude {label}"),
        (false, false) => format!("Claude {label} Subscription"),
    }
}

fn has_api_key(account: &Value) -> bool {
    field(account, "apiKeySource").is_some_and(|source| source != "none")
}

/// `ServerProviderAuth` from `initialize`'s `account`.
pub fn from_initialize(account: &Value) -> Value {
    let api_provider = field(account, "apiProvider");
    let token_source = field(account, "tokenSource");
    let email = field(account, "email");
    let subscription = field(account, "subscriptionType");
    let authenticated = api_provider.is_some_and(|p| p != "firstParty")
        || token_source.is_some_and(|t| t != "none")
        || has_api_key(account)
        || email.is_some()
        || subscription.is_some();
    if !authenticated {
        return json!({"status": "unauthenticated"});
    }
    let mut auth = json!({"status": "authenticated"});
    if let Some(email) = email {
        auth["email"] = json!(email);
    }
    let api_key = token_source.is_some_and(|t| {
        matches!(
            squash(t).as_str(),
            "apikey" | "anthropicapikey" | "anthropicauthtoken"
        )
    }) || has_api_key(account);
    if api_provider == Some("bedrock") {
        auth["type"] = json!("bedrock");
        auth["label"] = json!("Amazon Bedrock");
    } else if api_key {
        auth["type"] = json!("apiKey");
        auth["label"] = json!("Claude API Key");
    } else if let Some(subscription) = subscription {
        auth["type"] = json!(subscription);
        auth["label"] = json!(subscription_auth_label(subscription));
    }
    auth
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subscription_account_is_signed_in_with_its_plan() {
        // T3's `ClaudeCapabilitiesProbe.test.ts` account.
        assert_eq!(
            from_initialize(
                &json!({"email": "dev@example.com", "subscriptionType": "pro", "tokenSource": "oauth"})
            ),
            json!({"status": "authenticated", "email": "dev@example.com", "type": "pro",
                   "label": "Claude Pro Subscription"})
        );
        assert_eq!(
            from_initialize(&json!({"subscriptionType": "claude_max_20x_subscription"}))["label"],
            "Claude Ultra Subscription"
        );
    }

    #[test]
    fn keys_and_bedrock_are_named_and_nothing_is_signed_out() {
        assert_eq!(
            from_initialize(&json!({"tokenSource": "none", "apiKeySource": "ANTHROPIC_API_KEY"})),
            json!({"status": "authenticated", "type": "apiKey", "label": "Claude API Key"})
        );
        assert_eq!(
            from_initialize(&json!({"apiProvider": "bedrock", "tokenSource": "none"}))["label"],
            "Amazon Bedrock"
        );
        assert_eq!(
            from_initialize(&json!({"tokenSource": "none"})),
            json!({"status": "unauthenticated"})
        );
        assert_eq!(
            from_initialize(&json!({})),
            json!({"status": "unauthenticated"})
        );
    }
}

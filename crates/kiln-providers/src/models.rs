//! Model catalog types: `ServerProviderModel` and option descriptors
//! (`packages/contracts/src/server.ts`, `model.ts`), plus the client's `ModelSelection`.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModel {
    pub slug: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    pub is_custom: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_legacy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_text_generation: Option<bool>,
    pub capabilities: Option<ModelCapabilities>,
}

/// Legacy slugs from T3's bundled model manifest (1068d8a6). Unknown models stay visible.
pub fn is_legacy_model(driver: &str, slug: &str) -> Option<bool> {
    static LEGACY: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("legacy_models.json")).expect("bundled legacy models")
    });
    let slug = if driver == "codex" && slug.starts_with("openai.gpt-") {
        &slug["openai.".len()..]
    } else {
        slug
    };
    LEGACY[driver]
        .as_array()?
        .iter()
        .any(|entry| entry.as_str() == Some(slug))
        .then_some(true)
}

/// The catalogue name of the model Claude says it ran (`resolveClaudeReportedModelSlug`), from
/// T3's bundled model manifest (afdba59e). Claude reports dated ids the catalogue may not list;
/// one it does not know is kept as reported.
pub fn claude_reported_model_slug(reported: &str) -> String {
    #[derive(Deserialize)]
    struct Entry {
        slug: String,
        aliases: Vec<String>,
    }
    static CATALOG: std::sync::LazyLock<Vec<Entry>> = std::sync::LazyLock::new(|| {
        serde_json::from_str(include_str!("claude_model_names.json"))
            .expect("bundled Claude model names")
    });
    let resolve = |name: &str| {
        let name = name.trim();
        CATALOG
            .iter()
            .find(|entry| entry.slug == name)
            .or_else(|| {
                CATALOG.iter().find(|entry| {
                    let mut aliases = entry.aliases.iter();
                    aliases.any(|alias| alias.eq_ignore_ascii_case(name))
                })
            })
            .map(|entry| entry.slug.clone())
    };
    let undated = || {
        let (name, date) = reported.rsplit_once('-')?;
        (date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())).then(|| resolve(name))?
    };
    resolve(reported)
        .or_else(undated)
        .unwrap_or_else(|| reported.to_owned())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    pub option_descriptors: Vec<OptionDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum OptionDescriptor {
    Select {
        id: String,
        label: String,
        options: Vec<OptionChoice>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_value: Option<String>,
    },
    Boolean {
        id: String,
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_value: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChoice {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
}

/// `ModelSelection {model, options?: [{id, value}]}` (`modelSelection.ts`), without the
/// instance id, which the caller has already used to pick this adapter.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelSelection {
    pub model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub value: OptionValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    Text(String),
    Flag(bool),
}

impl ModelSelection {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            options: Vec::new(),
        }
    }

    pub fn with_option(mut self, id: impl Into<String>, value: OptionValue) -> Self {
        self.options.push(ModelOption {
            id: id.into(),
            value,
        });
        self
    }

    pub fn text_option(&self, id: &str) -> Option<&str> {
        self.options
            .iter()
            .find_map(|o| match (&o.value, o.id == id) {
                (OptionValue::Text(v), true) => Some(v.as_str()),
                _ => None,
            })
    }

    pub fn flag_option(&self, id: &str) -> Option<bool> {
        self.options
            .iter()
            .find_map(|o| match (&o.value, o.id == id) {
                (OptionValue::Flag(v), true) => Some(*v),
                _ => None,
            })
    }
}

/// `ServerProviderSlashCommand`: a command the provider's own composer would complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderSlashCommand {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What the command takes after its name (`ServerProviderSlashCommandInput.hint`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<SlashCommandInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlashCommandInput {
    pub hint: String,
}

/// `ServerProviderSkill`: a skill the provider found (`SKILL.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSkill {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_description: Option<String>,
    /// Claude's `disable-model-invocation`: only the user can invoke it, so composers offer it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_invocation_only: Option<bool>,
    /// Claude's `user-invocable: false`: only the agent can invoke it, so composers hide it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_invocable: Option<bool>,
}

/// What a provider reports about itself without a model call: its models, the slash commands
/// its composer completes and the skills it found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderProbe {
    pub models: Vec<ProviderModel>,
    pub slash_commands: Vec<ProviderSlashCommand>,
    pub skills: Vec<ProviderSkill>,
    /// The account's allowance, when the provider can be asked without a model call.
    pub usage: Option<UsageProbe>,
    /// The sign-in, as `ServerProviderAuth` (`{status, type?, label?, email?}`), when the
    /// provider tells.
    pub auth: Option<serde_json::Value>,
}

/// `ServerProviderUsageLimits` as a probe reads it: windows, or why there are none.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageProbe {
    Windows {
        windows: Vec<crate::events::UsageWindow>,
        /// A `$0` monthly spend cap has no percentage, so it cannot be a window.
        zero_spend_cap: bool,
    },
    /// `unavailable.reason`: `unsupported` (this account has no windows to read) or `probeFailed`.
    Unavailable {
        reason: UsageUnavailableReason,
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageUnavailableReason {
    Unsupported,
    ProbeFailed,
}

#[cfg(test)]
mod reported_tests {
    use super::claude_reported_model_slug as slug;

    #[test]
    fn a_reported_claude_model_reads_as_its_catalogue_name() {
        assert_eq!(slug("claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(slug("claude-opus-4-5-20251101"), "claude-opus-4-5");
        assert_eq!(slug("claude-haiku-4-5-20251001"), "claude-haiku-4-5");
        assert_eq!(slug("Claude-Opus-5.5"), "claude-opus-5-5");
        // An unknown id is kept whole, date and all.
        assert_eq!(
            slug("my-gateway-model-20260101"),
            "my-gateway-model-20260101"
        );
        assert_eq!(
            slug("us.anthropic.claude-opus-4-6-v1"),
            "us.anthropic.claude-opus-4-6-v1"
        );
    }
}

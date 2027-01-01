//! Providers and models as the environment's server config reports them (`ServerConfig.providers`),
//! and the pure logic behind the composer's provider/model/option pickers.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::types::{Handoff, HandoffEndpoint, ModelSelection, OptionValue, ProviderKind};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub is_default: bool,
}

/// A per-model option the user can set (reasoning effort, fast mode, …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionDescriptor {
    Select {
        id: String,
        label: String,
        choices: Vec<Choice>,
    },
    Flag {
        id: String,
        label: String,
        default: bool,
    },
}

impl OptionDescriptor {
    pub fn id(&self) -> &str {
        match self {
            Self::Select { id, .. } | Self::Flag { id, .. } => id,
        }
    }

    /// Whether `value` is one this option can be set to.
    pub fn allows(&self, value: &OptionValue) -> bool {
        match (self, value) {
            (Self::Select { choices, .. }, OptionValue::Choice(id)) => {
                choices.iter().any(|c| &c.id == id)
            }
            (Self::Flag { .. }, OptionValue::Flag(_)) => true,
            _ => false,
        }
    }

    fn default_value(&self) -> Option<OptionValue> {
        match self {
            Self::Select { choices, .. } => choices
                .iter()
                .find(|c| c.is_default)
                .or(choices.first())
                .map(|c| OptionValue::Choice(c.id.clone())),
            Self::Flag { default, .. } => Some(OptionValue::Flag(*default)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelEntry {
    pub slug: String,
    pub aliases: Vec<String>,
    pub name: String,
    pub is_default: bool,
    pub custom: bool,
    pub legacy: bool,
    pub supports_text_generation: bool,
    pub short_name: Option<String>,
    pub sub_provider: Option<String>,
    pub options: Vec<OptionDescriptor>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderInstance {
    pub instance_id: String,
    pub kind: ProviderKind,
    /// The advertised driver, including drivers outside Kiln's built-in set.
    pub driver: String,
    pub name: String,
    pub accent_color: Option<String>,
    /// Enabled, installed, healthy and available: sessions can start.
    pub usable: bool,
    /// Why it isn't usable (the server's message), if it said.
    pub note: Option<String>,
    pub models: Vec<ModelEntry>,
    /// The commands the provider's own composer completes (`/compact`).
    pub slash_commands: Vec<SlashCommandEntry>,
    /// The skills it found that a person may invoke.
    pub skills: Vec<SkillEntry>,
    /// The same in the folders the server was asked about (`workspaceSnapshots`), by folder.
    workspace_skills: Vec<(String, Vec<SkillEntry>)>,
    /// The provider can rewind a conversation (`supportsConversationRollback`), which "edit from
    /// here" needs.
    pub supports_rollback: bool,
    pub supports_text_generation: bool,
    /// Instances of one driver that share this can continue each other's conversations
    /// (`continuation.groupKey`).
    pub continuation_group: Option<String>,
    /// The account's allowance windows (`usageLimits`), when the server reports them.
    pub usage_limits: Option<super::usage::UsageLimits>,
    /// Who it is signed in as, for grouping limits by account.
    pub account: ProviderAccount,
}

/// What a snapshot says about the login behind a provider (`auth`, and the limits'
/// `credentialFingerprint`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAccount {
    pub enabled: bool,
    /// Enabled, installed and available: its limits belong on the Usage page.
    pub listed: bool,
    pub email: Option<String>,
    pub workspace_id: Option<String>,
    pub credential: Option<String>,
    /// The server says nobody is signed in (`auth.status: "unauthenticated"`).
    pub signed_out: bool,
}

/// `ServerProviderSlashCommand`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCommandEntry {
    pub name: String,
    pub description: Option<String>,
    /// What the command takes after its name.
    pub hint: Option<String>,
}

/// `ServerProviderSkill`, as the composer needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillEntry {
    /// What a prompt writes.
    pub name: String,
    /// What the picker shows instead of the name: a plugin's skill carries its plugin.
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub scope: Option<String>,
}

/// One environment's providers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    instances: Vec<ProviderInstance>,
    pub preferences: super::model_picker::Preferences,
}

/// A provider in the model picker menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerGroup {
    pub instance_id: String,
    pub label: String,
    pub usable: bool,
    pub note: Option<String>,
    pub models: Vec<PickerModel>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerModel {
    pub slug: String,
    pub name: String,
    pub selected: bool,
}

/// An option control in the composer for the selected model, with its current value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionRow {
    pub descriptor: OptionDescriptor,
    pub current: OptionValue,
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)?.as_str().filter(|s| !s.is_empty())
}

fn descriptor(v: &Value) -> Option<OptionDescriptor> {
    let id = str_of(v, "id")?.to_owned();
    let label = str_of(v, "label").unwrap_or(&id).to_owned();
    match str_of(v, "type")? {
        "select" => {
            let current = str_of(v, "currentValue");
            let choices: Vec<Choice> = v
                .get("options")?
                .as_array()?
                .iter()
                .filter_map(|c| {
                    let cid = str_of(c, "id")?.to_owned();
                    Some(Choice {
                        label: str_of(c, "label").unwrap_or(&cid).to_owned(),
                        is_default: c.get("isDefault").and_then(Value::as_bool) == Some(true)
                            || current == Some(cid.as_str()),
                        id: cid,
                    })
                })
                .collect();
            (!choices.is_empty()).then_some(OptionDescriptor::Select { id, label, choices })
        }
        "boolean" => Some(OptionDescriptor::Flag {
            default: v.get("currentValue").and_then(Value::as_bool) == Some(true),
            id,
            label,
        }),
        _ => None,
    }
}

fn model(v: &Value) -> Option<ModelEntry> {
    let slug = str_of(v, "slug")?.to_owned();
    Some(ModelEntry {
        aliases: v["aliases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        name: str_of(v, "name").unwrap_or(&slug).to_owned(),
        is_default: v["isDefault"] == true,
        custom: v["isCustom"] == true,
        legacy: v["isLegacy"] == true,
        supports_text_generation: v["supportsTextGeneration"] != false,
        short_name: str_of(v, "shortName").map(str::to_owned),
        sub_provider: str_of(v, "subProvider").map(str::to_owned),
        options: v
            .pointer("/capabilities/optionDescriptors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(descriptor).collect())
            .unwrap_or_default(),
        slug,
    })
}

fn slash_command(v: &Value) -> Option<SlashCommandEntry> {
    Some(SlashCommandEntry {
        name: str_of(v, "name")?.trim().to_owned(),
        description: str_of(v, "description").map(str::to_owned),
        hint: v
            .pointer("/input/hint")
            .and_then(Value::as_str)
            .filter(|h| !h.is_empty())
            .map(str::to_owned),
    })
}

/// `getProviderSkillsForSlashMenu`: enabled skills a person can invoke (not Claude's
/// `user-invocable: false`), the first of each name.
fn skills(v: &Value) -> Vec<SkillEntry> {
    let mut seen = std::collections::HashSet::new();
    v.get("skills")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| {
            s.get("enabled").and_then(Value::as_bool) != Some(false)
                && s.get("userInvocable").and_then(Value::as_bool) != Some(false)
        })
        .filter_map(|s| {
            let name = str_of(s, "name")?.trim().to_owned();
            seen.insert(name.to_lowercase()).then(|| SkillEntry {
                description: str_of(s, "shortDescription")
                    .or_else(|| str_of(s, "description"))
                    .map(str::to_owned),
                scope: str_of(s, "scope").map(str::to_owned),
                display_name: str_of(s, "displayName")
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .map(str::to_owned),
                name,
            })
        })
        .collect()
}

/// `ServerProvider.workspaceSnapshots`, reduced to each folder's skills.
fn workspace_skills(v: &Value) -> Vec<(String, Vec<SkillEntry>)> {
    let snapshots = v.get("workspaceSnapshots").and_then(Value::as_array);
    snapshots
        .into_iter()
        .flatten()
        .filter_map(|snapshot| Some((str_of(snapshot, "cwd")?.to_owned(), skills(snapshot))))
        .collect()
}

impl ProviderInstance {
    /// `resolveProviderSkillsForCwd`: the folder's own skills, else what is offered anywhere.
    pub fn skills_in(&self, cwd: Option<&str>) -> &[SkillEntry] {
        let mut folders = self.workspace_skills.iter();
        folders
            .find(|(folder, _)| Some(folder.as_str()) == cwd)
            .map_or(&self.skills, |(_, skills)| skills)
    }
}

fn instance_name(instance_id: &str, kind: ProviderKind) -> String {
    if instance_id == kind.default_instance_id() {
        return kind.label().to_owned();
    }

    // T3 humanizes custom instance IDs when their snapshots omit displayName.
    let mut name = String::new();
    let mut previous_lowercase = false;
    for ch in instance_id.chars() {
        if matches!(ch, '-' | '_') {
            if !name.is_empty() && !name.ends_with(' ') {
                name.push(' ');
            }
        } else if name.is_empty() || name.ends_with(' ') {
            name.extend(ch.to_uppercase());
        } else {
            if previous_lowercase && ch.is_uppercase() {
                name.push(' ');
            }
            name.push(ch);
        }
        previous_lowercase = ch.is_lowercase();
    }
    name.trim_end().to_owned()
}

fn instance(v: &Value) -> Option<ProviderInstance> {
    let instance_id = str_of(v, "instanceId")?.to_owned();
    let driver = str_of(v, "driver").unwrap_or(&instance_id);
    let flag = |key: &str, default: bool| v.get(key).and_then(Value::as_bool).unwrap_or(default);
    let usable = kiln_domain::new_thread::provider_usable(v);
    let kind = ProviderKind::from_instance(driver);
    Some(ProviderInstance {
        name: str_of(v, "displayName")
            .map_or_else(|| instance_name(&instance_id, kind), str::to_owned),
        driver: driver.to_owned(),
        accent_color: str_of(v, "accentColor").map(str::to_owned),
        note: str_of(v, "unavailableReason")
            .or_else(|| str_of(v, "message"))
            .filter(|_| !usable)
            .map(str::to_owned),
        models: v
            .get("models")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(model).collect())
            .unwrap_or_default(),
        slash_commands: v
            .get("slashCommands")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(slash_command).collect())
            .unwrap_or_default(),
        skills: skills(v),
        workspace_skills: workspace_skills(v),
        supports_rollback: flag("supportsConversationRollback", false),
        supports_text_generation: flag("supportsTextGeneration", true)
            && !v["usageLimits"]["zeroSpendCap"].as_bool().unwrap_or(false),
        continuation_group: v["continuation"]["groupKey"].as_str().map(str::to_owned),
        usage_limits: super::usage::UsageLimits::from_wire(v),
        account: {
            let auth = |key: &str| {
                v.get("auth")
                    .and_then(|auth| str_of(auth, key))
                    .map(str::to_owned)
            };
            ProviderAccount {
                enabled: flag("enabled", true),
                listed: flag("enabled", true)
                    && flag("installed", true)
                    && str_of(v, "availability") != Some("unavailable"),
                email: auth("email"),
                workspace_id: auth("workspaceId"),
                signed_out: auth("status").as_deref() == Some("unauthenticated"),
                credential: v
                    .get("usageLimits")
                    .and_then(|limits| str_of(limits, "credentialFingerprint"))
                    .map(str::to_owned),
            }
        },
        instance_id,
        kind,
        usable,
    })
}

impl ProviderInstance {
    /// It can start new work unattended: usable, and not signed out.
    pub fn can_run(&self) -> bool {
        self.usable && !self.account.signed_out
    }

    /// `resolveSelectableModel`: the listed model `value` means, by slug, name or alias.
    fn resolve_model(&self, value: &str) -> Option<&ModelEntry> {
        let by_slug = |slug: &str| self.models.iter().find(|m| m.slug == slug);
        let wanted = value.to_lowercase();
        by_slug(value)
            .or_else(|| self.models.iter().find(|m| m.name.to_lowercase() == wanted))
            .or_else(|| {
                self.models
                    .iter()
                    .find(|m| m.aliases.iter().any(|a| a.to_lowercase() == wanted))
            })
            .or_else(|| by_slug(built_in_alias(&self.driver, value)?))
    }
}

impl Catalog {
    /// Reads `ServerConfig.providers`. Entries that don't parse are skipped.
    pub fn from_wire(providers: &[Value]) -> Self {
        Self {
            preferences: Default::default(),
            instances: providers.iter().filter_map(instance).collect(),
        }
    }

    /// What the pickers offer when the server reports no providers (a server that predates
    /// the catalog, or one still starting): the three built-in drivers with demo models.
    pub fn fallback() -> Self {
        Self {
            preferences: Default::default(),
            instances: ProviderKind::ALL
                .into_iter()
                .map(|kind| ProviderInstance {
                    instance_id: kind.default_instance_id().to_owned(),
                    kind,
                    driver: kind.default_instance_id().to_owned(),
                    name: kind.label().to_owned(),
                    accent_color: None,
                    usable: true,
                    supports_rollback: false,
                    supports_text_generation: true,
                    continuation_group: None,
                    usage_limits: None,
                    account: ProviderAccount::default(),
                    note: None,
                    models: kind
                        .models()
                        .iter()
                        .enumerate()
                        .map(|(i, m)| ModelEntry {
                            aliases: Vec::new(),
                            slug: (*m).to_owned(),
                            name: format_model_slug_name(m),
                            is_default: i == 0,
                            custom: false,
                            legacy: false,
                            supports_text_generation: true,
                            short_name: None,
                            sub_provider: None,
                            options: Vec::new(),
                        })
                        .collect(),
                    slash_commands: Vec::new(),
                    skills: Vec::new(),
                    workspace_skills: Vec::new(),
                })
                .collect(),
        }
    }

    pub fn for_text_generation(&self) -> Self {
        let now = chrono::Utc::now();
        let mut catalog = self.clone();
        catalog.instances.retain(|provider| {
            provider.usable
                && provider.supports_text_generation
                && provider.usage_limits.as_ref().is_none_or(|limits| {
                    !limits.windows.iter().any(|window| {
                        window.used_percent >= 100.0
                            && window.resets_at.is_none_or(|reset| reset > now)
                    })
                })
        });
        for provider in &mut catalog.instances {
            provider
                .models
                .retain(|model| model.supports_text_generation);
            for model in &mut provider.models {
                model.options.retain(|option| {
                    matches!(option.id(), "effort" | "reasoningEffort")
                        || option.id().to_ascii_lowercase().contains("think")
                });
            }
        }
        catalog
    }

    pub fn is_empty(&self) -> bool {
        self.instances.iter().all(|i| i.models.is_empty())
    }

    pub fn instances(&self) -> &[ProviderInstance] {
        &self.instances
    }

    pub fn instance(&self, id: &str) -> Option<&ProviderInstance> {
        self.instances.iter().find(|i| i.instance_id == id)
    }

    pub fn model(&self, instance_id: &str, slug: &str) -> Option<&ModelEntry> {
        self.instance(instance_id)?
            .models
            .iter()
            .find(|m| m.slug == slug)
    }

    /// Provider groups for the model picker menu, with `current` marked.
    pub fn picker(&self, current: Option<&ModelSelection>) -> Vec<PickerGroup> {
        self.instances
            .iter()
            .filter(|i| !i.models.is_empty())
            .map(|i| PickerGroup {
                instance_id: i.instance_id.clone(),
                label: i.name.clone(),
                usable: i.usable,
                note: i.note.clone(),
                models: i
                    .models
                    .iter()
                    .map(|m| PickerModel {
                        slug: m.slug.clone(),
                        name: m.name.clone(),
                        selected: current
                            .is_some_and(|c| c.instance_id == i.instance_id && c.model == m.slug),
                    })
                    .collect(),
            })
            .collect()
    }

    /// The display name of a selection's model.
    pub fn model_label(&self, selection: &ModelSelection) -> String {
        self.model_name(&selection.instance_id, &selection.model)
    }

    /// What to call `model` of an instance: its name in the list, else a readable form of the
    /// ID (`resolveSubagentMetadata`, but with the full name the composer shows, not the short
    /// one).
    pub fn model_name(&self, instance_id: &str, model: &str) -> String {
        let model = model.trim();
        self.instance(instance_id)
            .and_then(|instance| instance.resolve_model(model))
            .map_or_else(|| format_model_slug_name(model), |m| m.name.clone())
    }

    /// The provider's display name for a selection (falls back to the driver's label).
    pub fn provider_label(&self, selection: &ModelSelection) -> String {
        self.instance(&selection.instance_id)
            .map_or_else(|| selection.provider.label().to_owned(), |i| i.name.clone())
    }

    /// "from GPT-5.4 to Opus": each side by its model, or its provider when that is not known
    /// (T3's `HandoffEndpoint`).
    pub fn handoff_label(&self, handoff: &Handoff) -> String {
        let label = |end: &HandoffEndpoint| match end.model.as_deref().map(str::trim) {
            Some(model) if !model.is_empty() => self.model_name(&end.instance_id, model),
            _ => self
                .instance(&end.instance_id)
                .map_or_else(|| end.instance_id.clone(), |i| i.name.clone()),
        };
        let from: Vec<_> = handoff.from.iter().map(label).collect();
        let to = label(&handoff.to);
        if from.is_empty() {
            format!("to {to}")
        } else {
            format!("from {} to {to}", from.join(", "))
        }
    }

    /// Whether a conversation held by `from` must be handed over for `to` to go on with it
    /// (`resolvePendingHandoff`).
    fn needs_handoff(&self, from: &str, to: &str) -> bool {
        let shared = match (self.instance(from), self.instance(to)) {
            (Some(from), Some(to)) => {
                from.driver == to.driver
                    && from.continuation_group.is_some()
                    && from.continuation_group == to.continuation_group
            }
            _ => false,
        };
        from != to && !shared
    }

    /// The handoff that sending with `selection` would make, after a run on `last_ran`.
    pub fn pending_handoff(
        &self,
        last_ran: &HandoffEndpoint,
        selection: &ModelSelection,
    ) -> Option<Handoff> {
        (self.instance(&selection.instance_id)?.usable
            && self.needs_handoff(&last_ran.instance_id, &selection.instance_id))
        .then(|| Handoff {
            from: vec![last_ran.clone()],
            to: HandoffEndpoint {
                instance_id: selection.instance_id.clone(),
                model: Some(selection.model.clone()),
            },
        })
    }

    /// Picking a model resets its options to the model's defaults.
    pub fn select_model(&self, instance_id: &str, slug: &str) -> Option<ModelSelection> {
        let instance = self.instance(instance_id)?;
        self.model(instance_id, slug)?;
        Some(ModelSelection {
            provider: instance.kind,
            instance_id: instance.instance_id.clone(),
            model: slug.to_owned(),
            options: Vec::new(),
        })
    }

    /// The selection a new thread starts with when nothing else says: the first usable
    /// provider's default model.
    pub fn default_selection(&self) -> Option<ModelSelection> {
        let instance = kiln_domain::new_thread::default_provider(
            &self.instances,
            |i| !i.models.is_empty(),
            |i| i.usable,
        )?;
        let model = kiln_domain::new_thread::default_model(&instance.models, |m| m.is_default)?;
        self.select_model(&instance.instance_id, &model.slug)
    }

    /// The option controls for `selection`'s model, each with its current value.
    pub fn option_rows(&self, selection: &ModelSelection) -> Vec<OptionRow> {
        let Some(model) = self.model(&selection.instance_id, &selection.model) else {
            return Vec::new();
        };
        model
            .options
            .iter()
            .filter_map(|d| {
                let picked = selection
                    .options
                    .iter()
                    .find(|(id, _)| id == d.id())
                    .map(|(_, v)| v.clone());
                let current = picked.or_else(|| d.default_value())?;
                Some(OptionRow {
                    descriptor: d.clone(),
                    current,
                })
            })
            .collect()
    }
}

/// `formatModelSlugName`: a readable name for a model no list names. IDs it does not recognise
/// are kept as they are.
fn format_model_slug_name(slug: &str) -> String {
    static GPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?i:gpt)-[0-9]").unwrap());
    static FAMILY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?i:claude-(opus|sonnet|haiku|fable)|gemini|grok|composer)-[0-9]").unwrap()
    });
    static MINOR_VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^((?i:claude-[a-z]+)-[0-9]+)-([0-9]{1,2})(-|\[|$)").unwrap());
    let (prefix, name) = slug.split_at(slug.rfind('/').map_or(0, |at| at + 1));
    let (name, separator) = if GPT.is_match(name) {
        (format!("GPT{}", &name["gpt".len()..]).into(), "-")
    } else if FAMILY.is_match(name) {
        (MINOR_VERSION.replace(name, "$1.$2$3"), " ")
    } else {
        return slug.to_owned();
    };
    let parts: Vec<String> = name
        .split('-')
        .map(|part| {
            let mut part = part.to_owned();
            if let Some(first) = part.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            part
        })
        .collect();
    format!("{prefix}{}", parts.join(separator))
}

/// `MODEL_SLUG_ALIASES_BY_PROVIDER`: short names T3 knows for a driver's models, whatever the
/// server lists.
fn built_in_alias(driver: &str, model: &str) -> Option<&'static str> {
    Some(match (driver, model) {
        ("codex", "gpt-5-codex" | "5.4") => "gpt-5.4",
        ("codex", "5.3" | "gpt-5.3") => "gpt-5.3-codex",
        ("codex", "5.3-spark" | "gpt-5.3-spark") => "gpt-5.3-codex-spark",
        ("cursor", "composer") => "composer-2",
        ("cursor", "composer-1") => "composer-1.5",
        ("cursor", "opus-4.6-thinking" | "opus-4.6") => "claude-opus-4-6",
        ("cursor", "sonnet-4.6-thinking" | "sonnet-4.6") => "claude-sonnet-4-6",
        ("cursor", "opus-4.5-thinking" | "opus-4.5") => "claude-opus-4-5",
        _ => return None,
    })
}

/// `selection` with one option set.
pub fn with_option(selection: &ModelSelection, id: &str, value: OptionValue) -> ModelSelection {
    let mut next = selection.clone();
    match next.options.iter_mut().find(|(k, _)| k == id) {
        Some(slot) => slot.1 = value,
        None => next.options.push((id.to_owned(), value)),
    }
    next
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Shaped like `ServerConfig.providers` from a real T3 server.
    fn providers() -> Vec<Value> {
        vec![
            json!({
                "instanceId": "codex", "driver": "codex", "displayName": "Codex",
                "enabled": true, "installed": true, "version": "0.9", "status": "ready",
                "auth": {"status": "authenticated"}, "checkedAt": "2026-11-29T10:00:00.000Z",
                "slashCommands": [],
                "models": [
                    {"slug": "gpt-5.5", "name": "GPT-5.5", "isCustom": false, "isDefault": true,
                     "capabilities": {"optionDescriptors": [
                        {"id": "reasoningEffort", "label": "Reasoning", "type": "select",
                         "options": [{"id": "low", "label": "Low"},
                                     {"id": "medium", "label": "Medium", "isDefault": true},
                                     {"id": "high", "label": "High"}]},
                        {"id": "fastMode", "label": "Fast mode", "type": "boolean"}]}},
                    {"slug": "gpt-5.5-mini", "name": "GPT-5.5 Mini", "isCustom": false,
                     "capabilities": null}
                ]
            }),
            json!({
                "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
                "enabled": true, "installed": true, "version": null, "status": "ready",
                "models": [{"slug": "claude-opus-5-5", "name": "Claude Opus 5.5",
                            "isCustom": false, "capabilities": null}]
            }),
            json!({
                "instanceId": "codex_work", "driver": "codex", "displayName": "Codex (work)",
                "enabled": true, "installed": false, "status": "error",
                "message": "codex CLI not found",
                "models": [{"slug": "gpt-5.5", "name": "GPT-5.5", "isCustom": false,
                            "capabilities": null}]
            }),
        ]
    }

    fn catalog() -> Catalog {
        Catalog::from_wire(&providers())
    }

    #[test]
    fn providers_and_models_come_from_the_server_config() {
        let c = catalog();
        let names: Vec<_> = c.picker(None).iter().map(|g| g.label.clone()).collect();
        assert_eq!(names, ["Codex", "Claude", "Codex (work)"]);
        let codex = &c.picker(None)[0];
        let models: Vec<_> = codex.models.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(models, ["GPT-5.5", "GPT-5.5 Mini"]);
    }

    #[test]
    fn unhealthy_instances_are_listed_but_unusable_with_the_servers_reason() {
        let groups = catalog().picker(None);
        assert!(groups[0].usable);
        assert!(!groups[2].usable);
        assert_eq!(groups[2].note.as_deref(), Some("codex CLI not found"));
        assert_eq!(groups[0].note, None);
    }

    #[test]
    fn the_current_selection_is_marked_by_instance_and_model() {
        let c = catalog();
        let current = c.select_model("codex_work", "gpt-5.5").unwrap();
        let groups = c.picker(Some(&current));
        assert!(groups[2].models[0].selected);
        assert!(!groups[0].models[0].selected, "same slug, other instance");
    }

    #[test]
    fn picking_a_model_selects_its_instance_and_resets_options() {
        let c = catalog();
        let sel = c.select_model("claudeAgent", "claude-opus-5-5").unwrap();
        assert_eq!(sel.provider, ProviderKind::ClaudeAgent);
        assert_eq!(sel.instance_id, "claudeAgent");
        assert!(sel.options.is_empty());
        assert!(c.select_model("claudeAgent", "nope").is_none());
    }

    #[test]
    fn option_rows_show_defaults_until_the_user_picks() {
        let c = catalog();
        let sel = c.select_model("codex", "gpt-5.5").unwrap();
        let rows = c.option_rows(&sel);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].current, OptionValue::Choice("medium".into()));
        assert_eq!(rows[1].current, OptionValue::Flag(false));

        let high = with_option(&sel, "reasoningEffort", OptionValue::Choice("high".into()));
        assert_eq!(
            c.option_rows(&high)[0].current,
            OptionValue::Choice("high".into())
        );
        // Setting again replaces rather than duplicating.
        let low = with_option(&high, "reasoningEffort", OptionValue::Choice("low".into()));
        assert_eq!(low.options.len(), 1);
        // A model without capabilities has no option rows.
        assert!(
            c.option_rows(&c.select_model("codex", "gpt-5.5-mini").unwrap())
                .is_empty()
        );
    }

    #[test]
    fn the_default_selection_is_the_first_usable_providers_default_model() {
        let sel = catalog().default_selection().unwrap();
        assert_eq!(
            (sel.instance_id.as_str(), sel.model.as_str()),
            ("codex", "gpt-5.5")
        );
    }

    #[test]
    fn an_empty_server_catalog_falls_back_to_the_built_in_list() {
        let empty = Catalog::from_wire(&[]);
        assert!(empty.is_empty());
        let fb = Catalog::fallback();
        assert_eq!(fb.picker(None).len(), 4);
        assert_eq!(
            fb.default_selection().unwrap().provider,
            ProviderKind::Codex
        );
    }

    #[test]
    fn a_model_the_server_no_longer_lists_gets_a_readable_name() {
        let c = catalog();
        let old = ModelSelection::new(ProviderKind::Codex, "gpt-4");
        assert_eq!(c.model_label(&old), "GPT-4");
        assert_eq!(c.provider_label(&old), "Codex");
        let known = c.select_model("codex", "gpt-5.5").unwrap();
        assert_eq!(c.model_label(&known), "GPT-5.5");
        let gone = ModelSelection::new(ProviderKind::ClaudeAgent, "claude-opus-5-6");
        assert_eq!(c.model_label(&gone), "Claude Opus 5.6");
    }

    /// A list that names `opus` as an alias, and Codex and Cursor models T3 has built-in aliases
    /// for (`MODEL_SLUG_ALIASES_BY_PROVIDER`).
    fn aliased() -> Catalog {
        Catalog::from_wire(&[
            json!({"instanceId": "claudeAgent", "driver": "claudeAgent", "models": [
                {"slug": "claude-opus-5-6", "name": "Opus 5.6", "aliases": ["opus", "opus-5.6"]},
                {"slug": "claude-sonnet-5-6", "name": "Sonnet 5.6"}]}),
            json!({"instanceId": "codex_work", "driver": "codex", "models": [
                {"slug": "gpt-5.3-codex", "name": "GPT-5.3 Codex"}]}),
            json!({"instanceId": "cursor", "driver": "cursor", "models": [
                {"slug": "claude-opus-4-6", "name": "Opus 4.6"}]}),
        ])
    }

    #[test]
    fn a_label_finds_the_model_by_slug_name_or_alias() {
        let c = aliased();
        let label = |instance: &str, model: &str| {
            c.model_label(&ModelSelection {
                instance_id: instance.into(),
                ..ModelSelection::new(ProviderKind::Codex, model)
            })
        };
        assert_eq!(label("claudeAgent", "claude-opus-5-6"), "Opus 5.6");
        assert_eq!(label("claudeAgent", "opus"), "Opus 5.6");
        assert_eq!(label("claudeAgent", " OPUS "), "Opus 5.6");
        assert_eq!(label("claudeAgent", "sonnet 5.6"), "Sonnet 5.6");
        assert_eq!(label("codex_work", "5.3"), "GPT-5.3 Codex");
        assert_eq!(label("cursor", "opus-4.6-thinking"), "Opus 4.6");
        // Built-in aliases belong to one driver, and lead nowhere when the model is not listed.
        assert_eq!(label("claudeAgent", "5.3"), "5.3");
        assert_eq!(label("codex_work", "5.4"), "5.4");
        // An instance the server does not have.
        assert_eq!(label("gone", "opus"), "opus");
    }

    #[test]
    fn a_handoff_names_its_models_the_same_way() {
        let end = |instance: &str, model: &str| HandoffEndpoint {
            instance_id: instance.into(),
            model: Some(model.into()),
        };
        let handoff = Handoff {
            from: vec![end("codex_work", "gpt-5.1-codex-max")],
            to: end("claudeAgent", "opus"),
        };
        assert_eq!(
            aliased().handoff_label(&handoff),
            "from GPT-5.1-Codex-Max to Opus 5.6"
        );
    }

    /// Expected values are what T3's `formatModelSlugName` returns.
    #[test]
    fn slugs_read_as_t3_formats_them() {
        for (slug, name) in [
            ("claude-opus-5-6", "Claude Opus 5.6"),
            ("claude-opus-5", "Claude Opus 5"),
            ("claude-opus-5-5[1m]", "Claude Opus 5.5[1m]"),
            ("claude-opus-4-6-thinking", "Claude Opus 4.6 Thinking"),
            ("claude-sonnet-4-20250514", "Claude Sonnet 4 20250514"),
            ("anthropic/claude-haiku-4-5", "anthropic/Claude Haiku 4.5"),
            ("gemini-3-pro", "Gemini 3 Pro"),
            ("composer-2", "Composer 2"),
            ("gpt-5.5-codex", "GPT-5.5-Codex"),
            ("openai/gpt-5.4", "openai/GPT-5.4"),
            ("opus", "opus"),
            ("claude-instant-1", "claude-instant-1"),
            ("mistral-large-4-0", "mistral-large-4-0"),
            ("gpt-oss", "gpt-oss"),
        ] {
            assert_eq!(format_model_slug_name(slug), name);
        }
    }
}

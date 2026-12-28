//! UI preferences kept across launches (`<home>/ui-preferences.json`). Parsing drops unknown
//! or malformed parts so a partially valid file can still be loaded.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize as _;
use serde_json::{Value, json};

use super::Surface;
use super::notifications::{NotificationMode, NotificationSettings};
use super::queue::FollowUp;
use super::types::{ModelSelection, OptionValue, ProviderKind};
use super::usage_page::UsagePagePreferences;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [ThemePreference; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn wire(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.wire() == value)
    }

    /// system → light → dark → system.
    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }
}

/// How the sidebar lists threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SidebarListMode {
    /// One list across every machine and project; rows say which they belong to (as T3).
    #[default]
    Merged,
    /// Collapsible machine groups, projects merged inside each.
    ByMachine,
    /// Collapsible project groups (matched across machines), machines merged inside each.
    ByProject,
}

impl SidebarListMode {
    pub const ALL: [SidebarListMode; 3] = [Self::Merged, Self::ByMachine, Self::ByProject];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::ByMachine => "byMachine",
            Self::ByProject => "byProject",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Merged => "Merged",
            Self::ByMachine => "By machine",
            Self::ByProject => "By project",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.wire() == value)
    }
}

/// Which thread actions ask first: T3's per-device `confirmThreadArchive`, `confirmThreadDelete`
/// and `confirmThreadUnpin` settings, with its defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Confirmations {
    /// Ask before archiving a thread (off by default).
    pub thread_archive: bool,
    /// Ask before deleting a thread and its history (on by default).
    pub thread_delete: bool,
    /// Ask before moving a thread out of the pinned section (off by default).
    pub thread_unpin: bool,
}

impl Default for Confirmations {
    fn default() -> Self {
        Self {
            thread_archive: false,
            thread_delete: true,
            thread_unpin: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Preferences {
    pub last_editor: Option<kiln_protocol::editor::EditorId>,
    pub opened_over_ssh: std::collections::BTreeSet<String>,
    pub theme: ThemePreference,
    pub sidebar_mode: SidebarListMode,
    pub confirmations: Confirmations,
    pub notifications: NotificationSettings,
    /// What Enter does while the agent works (T3's `followUpBehavior`).
    pub follow_up: FollowUp,
    pub default_model: Option<ModelSelection>,
    /// Project id → the model last picked there.
    pub last_models: BTreeMap<String, ModelSelection>,
    /// Provider driver → what this app starts its new threads as (Kiln-only).
    pub default_surfaces: BTreeMap<String, Surface>,
    pub workspaces: WorkspacePreferences,
    /// Settings → Usage: its metric, period and hidden providers.
    pub usage_page: UsagePagePreferences,
    /// Quit no longer says that the server goes on ("Don't show again").
    pub quit_notice_dismissed: bool,
}

/// A named group of projects in this client.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProjectWorkspace {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspacePreferences {
    pub(super) ordered: Vec<ProjectWorkspace>,
    pub(super) active: Option<String>,
    pub(super) assignments: BTreeMap<String, String>,
}

impl WorkspacePreferences {
    pub(super) fn contains(&self, id: &str) -> bool {
        self.ordered.iter().any(|workspace| workspace.id == id)
    }

    fn from_json(value: &Value) -> Self {
        let mut prefs = Self::default();
        if let Some(items) = value.get("workspaces").and_then(Value::as_array) {
            for item in items {
                if let (Some(id), Some(name)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("name").and_then(Value::as_str).map(str::trim),
                ) && !id.trim().is_empty()
                    && !name.is_empty()
                    && !prefs.contains(id)
                {
                    prefs.ordered.push(ProjectWorkspace {
                        id: id.into(),
                        name: name.into(),
                    });
                }
            }
        }
        prefs.active = value
            .get("activeWorkspace")
            .and_then(Value::as_str)
            .filter(|id| prefs.contains(id))
            .map(str::to_owned);
        if let Some(assignments) = value.get("projectWorkspaces").and_then(Value::as_object) {
            prefs.assignments = assignments
                .iter()
                .filter_map(|(key, value)| {
                    let id = value.as_str()?;
                    (!key.trim().is_empty() && prefs.contains(id)).then(|| (key.clone(), id.into()))
                })
                .collect();
        }
        prefs
    }
}

/// Option selections as the wire sends them: `[{id, value}]`, or the legacy `{id: value}`.
pub fn parse_options(value: &Value) -> Vec<(String, OptionValue)> {
    let one = |id: &str, value: &Value| {
        let id = id.trim();
        match value {
            Value::String(s) if !id.is_empty() && !s.trim().is_empty() => {
                Some((id.to_owned(), OptionValue::Choice(s.trim().to_owned())))
            }
            Value::Bool(b) if !id.is_empty() => Some((id.to_owned(), OptionValue::Flag(*b))),
            _ => None,
        }
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| one(item.get("id")?.as_str()?, item.get("value")?))
            .collect(),
        Value::Object(map) => map.iter().filter_map(|(k, v)| one(k, v)).collect(),
        _ => Vec::new(),
    }
}

pub fn options_json(options: &[(String, OptionValue)]) -> Value {
    Value::Array(
        options
            .iter()
            .map(|(id, value)| {
                json!({"id": id, "value": match value {
                    OptionValue::Choice(c) => Value::String(c.clone()),
                    OptionValue::Flag(f) => Value::Bool(*f),
                }})
            })
            .collect(),
    )
}

fn model_json(model: &ModelSelection) -> Value {
    json!({
        "instanceId": model.instance_id,
        "model": model.model,
        "options": options_json(&model.options),
    })
}

fn model_from_json(value: &Value) -> Option<ModelSelection> {
    let instance_id = value.get("instanceId")?.as_str()?.to_owned();
    let model = value.get("model")?.as_str()?.to_owned();
    Some(ModelSelection {
        provider: ProviderKind::from_instance(&instance_id),
        instance_id,
        model,
        options: value.get("options").map(parse_options).unwrap_or_default(),
    })
}

impl Preferences {
    pub fn to_json(&self) -> Value {
        json!({
            "theme": self.theme.wire(),
            "lastEditor": self.last_editor,
            "editorSshOpened": self.opened_over_ssh,
            "sidebarListMode": self.sidebar_mode.wire(),
            "confirmThreadArchive": self.confirmations.thread_archive,
            "confirmThreadDelete": self.confirmations.thread_delete,
            "confirmThreadUnpin": self.confirmations.thread_unpin,
            "notificationMode": self.notifications.mode.wire(),
            "inAppNotificationsEnabled": self.notifications.in_app,
            "followUpBehavior": self.follow_up.wire(),
            "defaultModel": self.default_model.as_ref().map(model_json),
            "lastModels": self.last_models.iter()
                .map(|(project, model)| (project.clone(), model_json(model)))
                .collect::<serde_json::Map<_, _>>(),
            "defaultSurfaces": self.default_surfaces,
            "workspaces": self.workspaces.ordered,
            "activeWorkspace": self.workspaces.active,
            "projectWorkspaces": self.workspaces.assignments,
            "usagePage": self.usage_page.to_json(),
            "quitNoticeDismissed": self.quit_notice_dismissed,
        })
    }

    pub fn from_json(value: &Value) -> Self {
        Self {
            last_editor: serde_json::from_value(value["lastEditor"].clone()).unwrap_or_default(),
            opened_over_ssh: serde_json::from_value(value["editorSshOpened"].clone())
                .unwrap_or_default(),
            theme: value
                .get("theme")
                .and_then(Value::as_str)
                .and_then(ThemePreference::parse)
                .unwrap_or_default(),
            sidebar_mode: value
                .get("sidebarListMode")
                .and_then(Value::as_str)
                .and_then(SidebarListMode::parse)
                .unwrap_or_default(),
            confirmations: {
                let default = Confirmations::default();
                let flag = |key: &str, fallback: bool| {
                    value.get(key).and_then(Value::as_bool).unwrap_or(fallback)
                };
                Confirmations {
                    thread_archive: flag("confirmThreadArchive", default.thread_archive),
                    thread_delete: flag("confirmThreadDelete", default.thread_delete),
                    thread_unpin: flag("confirmThreadUnpin", default.thread_unpin),
                }
            },
            notifications: NotificationSettings {
                mode: value
                    .get("notificationMode")
                    .and_then(Value::as_str)
                    .and_then(NotificationMode::parse)
                    .unwrap_or_default(),
                in_app: value
                    .get("inAppNotificationsEnabled")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
            },
            follow_up: value
                .get("followUpBehavior")
                .and_then(Value::as_str)
                .and_then(FollowUp::parse)
                .unwrap_or_default(),
            default_model: value.get("defaultModel").and_then(model_from_json),
            last_models: value
                .get("lastModels")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(k, v)| Some((k.clone(), model_from_json(v)?)))
                        .collect()
                })
                .unwrap_or_default(),
            default_surfaces: value
                .get("defaultSurfaces")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter_map(|(driver, surface)| {
                            Some((driver.clone(), Surface::deserialize(surface).ok()?))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            workspaces: WorkspacePreferences::from_json(value),
            usage_page: UsagePagePreferences::from_json(&value["usagePage"]),
            quit_notice_dismissed: value["quitNoticeDismissed"].as_bool().unwrap_or_default(),
        }
    }

    /// Missing or unreadable files give the defaults.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .map(|v| Self::from_json(&v))
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(&self.to_json()).unwrap_or_default();
        // Write-then-rename so a crash never leaves half a file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(instance: &str, slug: &str, options: Vec<(String, OptionValue)>) -> ModelSelection {
        ModelSelection {
            provider: ProviderKind::from_instance(instance),
            instance_id: instance.into(),
            model: slug.into(),
            options,
        }
    }

    #[test]
    fn preferences_round_trip_through_json_and_the_file() {
        let prefs = Preferences {
            last_editor: Some(kiln_protocol::editor::EditorId::Zed),
            opened_over_ssh: ["remote".to_owned()].into(),
            theme: ThemePreference::Dark,
            sidebar_mode: SidebarListMode::ByProject,
            confirmations: Confirmations {
                thread_archive: true,
                thread_delete: false,
                thread_unpin: true,
            },
            notifications: NotificationSettings {
                mode: NotificationMode::NotificationsAndSound,
                in_app: true,
            },
            follow_up: FollowUp::Queue,
            default_model: Some(model(
                "claudeAgent",
                "claude-opus-5-5",
                vec![("effort".into(), OptionValue::Choice("high".into()))],
            )),
            last_models: [(
                "p1".to_owned(),
                model(
                    "codex_work",
                    "gpt-5.5",
                    vec![("fast".into(), OptionValue::Flag(true))],
                ),
            )]
            .into(),
            default_surfaces: [("claudeAgent".to_owned(), Surface::Terminal)].into(),
            workspaces: WorkspacePreferences::default(),
            usage_page: UsagePagePreferences {
                metric: crate::model::usage_page::UsageMetric::Tokens,
                ..Default::default()
            },
            quit_notice_dismissed: true,
        };
        assert_eq!(Preferences::from_json(&prefs.to_json()), prefs);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/ui-preferences.json");
        prefs.save(&path).unwrap();
        assert_eq!(Preferences::load(&path), prefs);
    }

    #[test]
    fn workspace_preferences_keep_display_order_and_drop_dangling_ids() {
        let prefs = Preferences::from_json(&json!({
            "workspaces": [
                {"id": "work", "name": "Work"},
                {"id": "broken"},
                {"id": "personal", "name": "Personal"},
                {"id": "work", "name": "Duplicate"}
            ],
            "activeWorkspace": "deleted",
            "projectWorkspaces": {
                "repo:example/work": "work",
                "title:old": "deleted",
                "title:malformed": 1
            }
        }));
        let json = prefs.to_json();
        assert_eq!(
            json["workspaces"],
            json!([{"id": "work", "name": "Work"}, {"id": "personal", "name": "Personal"}])
        );
        assert_eq!(json["activeWorkspace"], Value::Null);
        assert_eq!(
            json["projectWorkspaces"],
            json!({"repo:example/work": "work"})
        );

        let mut json = json;
        json["activeWorkspace"] = json!("personal");
        let prefs = Preferences::from_json(&json);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui-preferences.json");
        prefs.save(&path).unwrap();
        let loaded = Preferences::load(&path);
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.to_json()["activeWorkspace"], "personal");
    }

    #[test]
    fn missing_malformed_or_partial_files_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Preferences::load(&dir.path().join("nope.json")),
            Preferences::default()
        );
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{not json").unwrap();
        assert_eq!(Preferences::load(&bad), Preferences::default());
        let partial = Preferences::from_json(&json!({
            "theme": "neon",
            "defaultModel": {"model": "x"},
            "lastModels": {"p": {"instanceId": "codex", "model": "m"}, "q": 3},
            "defaultSurfaces": {"claudeAgent": "terminal", "codex": "hologram", "vibe": 1}
        }));
        assert_eq!(partial.theme, ThemePreference::System);
        assert_eq!(partial.sidebar_mode, SidebarListMode::Merged);
        let unknown = Preferences::from_json(&json!({"sidebarListMode": "grid"}));
        assert_eq!(unknown.sidebar_mode, SidebarListMode::Merged);
        assert_eq!(partial.default_model, None);
        assert_eq!(partial.last_models.len(), 1);
        assert_eq!(
            partial.default_surfaces,
            [("claudeAgent".to_owned(), Surface::Terminal)].into()
        );
        assert_eq!(partial.last_models["p"].provider, ProviderKind::Codex);
    }

    #[test]
    fn confirmations_default_as_in_t3_and_survive_a_partial_file() {
        let defaults = Confirmations::default();
        assert!(!defaults.thread_archive && defaults.thread_delete && !defaults.thread_unpin);
        // An old file with none of them keeps T3's defaults rather than turning them all off.
        assert_eq!(Preferences::from_json(&json!({})).confirmations, defaults);
        let some = Preferences::from_json(&json!({"confirmThreadDelete": false}));
        assert_eq!(
            some.confirmations,
            Confirmations {
                thread_delete: false,
                ..defaults
            }
        );
    }

    #[test]
    fn notification_settings_use_t3s_keys_and_default_to_off() {
        assert_eq!(
            Preferences::from_json(&json!({})).notifications,
            NotificationSettings::default()
        );
        let json = Preferences {
            notifications: NotificationSettings {
                mode: NotificationMode::Sound,
                in_app: true,
            },
            ..Preferences::default()
        }
        .to_json();
        assert_eq!(json["notificationMode"], "sound");
        assert_eq!(json["inAppNotificationsEnabled"], true);
        // An unknown mode falls back to off rather than failing the load.
        let odd = Preferences::from_json(&json!({"notificationMode": "loud"}));
        assert_eq!(odd.notifications.mode, NotificationMode::Off);
    }

    #[test]
    fn the_theme_cycles_system_light_dark() {
        assert_eq!(ThemePreference::System.next(), ThemePreference::Light);
        assert_eq!(ThemePreference::Light.next(), ThemePreference::Dark);
        assert_eq!(ThemePreference::Dark.next(), ThemePreference::System);
        assert_eq!(ThemePreference::parse("dark"), Some(ThemePreference::Dark));
    }
}

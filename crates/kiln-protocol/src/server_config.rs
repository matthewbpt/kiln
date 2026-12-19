//! Environment identity, the server config stream and the lifecycle stream
//! (`packages/contracts/src/environment.ts`, `packages/contracts/src/server.ts`).
//! See `fa800c2:docs/reference/protocol.md` §3.3, §5, §6.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::ServerAuthDescriptor;

/// `ExecutionEnvironmentDescriptor`: `GET /.well-known/t3/environment` and `ServerConfig.environment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionEnvironmentDescriptor {
    pub environment_id: String,
    pub label: String,
    pub platform: EnvironmentPlatform,
    pub server_version: String,
    /// Absent means 1. Clients require 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_migration: Option<i64>,
    pub capabilities: EnvironmentCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentPlatform {
    pub os: PlatformOs,
    pub arch: PlatformArch,
    /// `server`, `cloud`, `linux`, `desktop`, `laptop`, `mac-mini`, `mac-studio`; unknown kinds
    /// are dropped by TS decoders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl EnvironmentPlatform {
    /// The platform this process runs on.
    pub fn current() -> Self {
        EnvironmentPlatform {
            os: match std::env::consts::OS {
                "macos" => PlatformOs::Darwin,
                "linux" => PlatformOs::Linux,
                "windows" => PlatformOs::Windows,
                _ => PlatformOs::Unknown,
            },
            arch: match std::env::consts::ARCH {
                "aarch64" => PlatformArch::Arm64,
                "x86_64" => PlatformArch::X64,
                _ => PlatformArch::Other,
            },
            machine: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformOs {
    Darwin,
    Linux,
    Windows,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformArch {
    Arm64,
    X64,
    #[serde(other)]
    Other,
}

/// Server capability flags. Absent means unsupported.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvironmentCapabilities {
    #[serde(default)]
    pub repository_identity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_probe: Option<bool>,
    /// Advertise only with DPoP support: mobile then pairs with DPoP instead of bearer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token_renewal: Option<bool>,
    /// The ~90 other optional flags, kept as received.
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

/// `ServerConfig` (`packages/contracts/src/server.ts:743-807`). Required fields are typed; the
/// optional feature flags ride in `other`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub environment: ExecutionEnvironmentDescriptor,
    pub auth: ServerAuthDescriptor,
    pub cwd: String,
    pub keybindings_config_path: String,
    pub keybindings: Vec<Value>,
    pub issues: Vec<Value>,
    pub providers: Vec<Value>,
    pub available_editors: Vec<crate::editor::EditorId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_open_targets: Option<Vec<crate::editor::RemoteOpenTarget>>,
    pub observability: ServerObservability,
    /// `ServerSettings`; see [`default_server_settings`].
    pub settings: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<String>,
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerObservability {
    pub logs_directory_path: String,
    pub local_tracing_enabled: bool,
    pub otlp_traces_enabled: bool,
    pub otlp_metrics_enabled: bool,
    pub otlp_logs_enabled: bool,
}

/// The TS `DEFAULT_SERVER_SETTINGS`, encoded (from `fixtures/ws/server-config-snapshot.event.json`).
pub fn default_server_settings() -> Value {
    serde_json::from_str(include_str!("default_server_settings.json"))
        .expect("embedded default settings are valid JSON")
}

/// `subscribeServerConfig` payload: opt-ins for extra event kinds. `null` means absent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeServerConfigInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_themes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limit_sources: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pressure: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_limits_command: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_snapshots_on_demand: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_catalogs_on_demand: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_catalog_digests: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_status_deltas: Option<bool>,
}

/// One `subscribeServerConfig` item. The first one on a stream must be a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfigStreamEvent {
    /// Always 1.
    pub version: u32,
    #[serde(flatten)]
    pub event: ServerConfigEvent,
}

impl ServerConfigStreamEvent {
    pub fn snapshot(config: ServerConfig) -> Self {
        ServerConfigStreamEvent {
            version: 1,
            event: ServerConfigEvent::Snapshot {
                config: Box::new(config),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerConfigEvent {
    Snapshot { config: Box<ServerConfig> },
    KeybindingsUpdated { payload: Value },
    ProviderStatuses { payload: Value },
    ProviderStatusDeltas { payload: Value },
    SettingsUpdated { payload: Value },
    EnvironmentThemesUpdated { payload: Value },
    UsageLimitSourcesUpdated { payload: Value },
    HostPressureUpdated { payload: Value },
}

/// `server.probe` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerProbeResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<String>,
}

/// One `subscribeServerLifecycle` item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerLifecycleStreamEvent {
    /// Always 1.
    pub version: u32,
    pub sequence: u64,
    #[serde(flatten)]
    pub event: ServerLifecycleEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerLifecycleEvent {
    Welcome { payload: ServerLifecycleWelcome },
    Ready { payload: ServerLifecycleReady },
    LegacyThreadMigration { payload: Value },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerLifecycleWelcome {
    pub environment: ExecutionEnvironmentDescriptor,
    pub cwd: String,
    pub project_name: String,
    /// `bootstrapStatus`, `bootstrapProjectId`, … (desktop bootstrap only).
    #[serde(flatten)]
    pub other: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerLifecycleReady {
    pub at: String,
    pub environment: ExecutionEnvironmentDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_outcome: Option<Value>,
}

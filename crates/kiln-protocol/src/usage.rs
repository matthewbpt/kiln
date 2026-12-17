//! `server.getUsageSummary` and `server.refreshUsageRates` (`packages/contracts/src/usage.ts`).
//!
//! Arrays decode as T3's `ForwardCompatibleArray`: an element this build cannot read (an unknown
//! provider, status or cost source) is dropped, not the whole summary.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

/// Bumped for incompatible `UsageSummary` changes.
pub const USAGE_CONTRACT_VERSION: u32 = 6;
/// The oldest contract version whose summaries still merge.
pub const USAGE_MERGE_COMPATIBLE_SINCE: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageProviderKind {
    Antigravity,
    Claude,
    Codex,
    Cursor,
    Grok,
    Muse,
    Opencode,
    Pi,
    Vibe,
}

impl UsageProviderKind {
    /// The wire literal.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Grok => "grok",
            Self::Muse => "muse",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
            Self::Vibe => "vibe",
        }
    }
}

/// Antigravity's Gemini and third-party allowance pools meter different model families.
pub fn antigravity_window_applies(id: &str, model: &str) -> bool {
    let pool = id.split_once('-').map(|(pool, _)| pool);
    let family = model.split_once('-').map(|(family, _)| family);
    !matches!(
        (pool, family),
        (Some("gemini"), Some("claude" | "gpt")) | (Some("3p"), Some("gemini"))
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageResolution {
    #[default]
    Day,
    Hour,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UsageCostSource {
    ProviderReported,
    ModelPriced,
    Unpriced,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTokenTotals {
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    /// Part of `output_tokens`.
    pub reasoning_tokens: u64,
}

impl UsageTokenTotals {
    /// Every token processed. Reasoning is already in output.
    pub fn processed(&self) -> u64 {
        self.uncached_input_tokens
            + self.cached_input_tokens
            + self.cache_creation_tokens
            + self.output_tokens
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCategoryCost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBucket {
    /// `YYYY-MM-DD` in the requested zone.
    pub day: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hour_start: Option<String>,
    pub provider: UsageProviderKind,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub totals: UsageTokenTotals,
    pub cost_usd: f64,
    pub cache_savings_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_cost_usd: Option<UsageCategoryCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultrafast_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_premium_usd: Option<f64>,
    pub cost_source: UsageCostSource,
    pub records: u64,
    pub unpriced_records: u64,
    /// Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpriced_tokens: Option<u64>,
    pub sessions: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSourceFingerprint {
    pub host_id: String,
    pub provider: UsageProviderKind,
    pub resolved_home_path: String,
    /// `dev:ino` of the transcript directory.
    pub volume_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_source_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageSourceStatus {
    Ok,
    Missing,
    Partial,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSource {
    pub fingerprint: UsageSourceFingerprint,
    pub status: UsageSourceStatus,
    pub scanned_files: u64,
    pub skipped_files: u64,
    pub malformed_records: u64,
    pub distinct_sessions: u64,
    pub message: Option<String>,
    /// A saved answer: ask again with `awaitRefresh` for fresh data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refreshing: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsagePricingStatus {
    Fresh,
    Cached,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsagePricing {
    pub status: UsagePricingStatus,
    pub source: String,
    pub fetched_at: Option<String>,
    pub known_models: u64,
}

/// An enabled provider whose usage files T3 has not been allowed to read yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAccessRequest {
    pub instance_id: String,
    pub driver: String,
    pub provider: UsageProviderKind,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummaryInput {
    pub since_day: String,
    pub until_day: String,
    /// IANA zone the days are cut in.
    pub time_zone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<UsageResolution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub await_refresh: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provisional: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stale_ms: Option<u64>,
    /// `UsageModelFilter`, passed through from the environment's settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_filter: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub contract_version: u32,
    pub read_at: String,
    pub time_zone: String,
    pub since_day: String,
    pub until_day: String,
    #[serde(deserialize_with = "readable")]
    pub buckets: Vec<UsageBucket>,
    #[serde(deserialize_with = "readable")]
    pub sources: Vec<UsageSource>,
    pub pricing: UsagePricing,
    pub scan_duration_ms: u64,
    /// The filter the server applied; absent means unfiltered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_filter: Option<serde_json::Value>,
    #[serde(
        default,
        deserialize_with = "readable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub access_requests: Vec<UsageAccessRequest>,
}

/// The elements of an array that decode.
fn readable<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Vec::<serde_json::Value>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

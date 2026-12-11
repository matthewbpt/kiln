//! Made-up usage figures for the demo and screenshots: a few models, busier on some days.

use kiln_client::usage::format;
use kiln_protocol::usage::{
    USAGE_CONTRACT_VERSION, UsageBucket, UsageCategoryCost, UsageCostSource, UsagePricing,
    UsagePricingStatus, UsageProviderKind, UsageSource, UsageSourceFingerprint, UsageSourceStatus,
    UsageSummary, UsageSummaryInput, UsageTokenTotals,
};

use crate::model::EnvironmentId;

/// Provider, model, dollars per million tokens (`None`: no known price), and weight.
const MODELS: [(UsageProviderKind, &str, Option<f64>, u64); 4] = [
    (UsageProviderKind::Claude, "claude-opus-5-5", Some(1.1), 9),
    (UsageProviderKind::Claude, "claude-sonnet-5-5", Some(0.6), 5),
    (UsageProviderKind::Codex, "gpt-5.5-codex", Some(0.45), 6),
    (UsageProviderKind::Codex, "codex-nightly-preview", None, 1),
];

pub(super) fn summary(environment: &EnvironmentId, window: &UsageSummaryInput) -> UsageSummary {
    // The second machine works less.
    let scale = if environment.as_str() == "env-local" {
        10
    } else {
        3
    };
    let periods: Vec<(String, Option<String>)> = match (&window.since_time, &window.until_time) {
        (Some(since), Some(until)) => format::enumerate_hour_starts(since, until)
            .into_iter()
            .map(|hour| (hour[..10].to_owned(), Some(hour)))
            .collect(),
        _ => format::enumerate_days(&window.since_day, &window.until_day)
            .into_iter()
            .map(|day| (day, None))
            .collect(),
    };
    let mut buckets = Vec::new();
    for (index, (day, hour_start)) in periods.iter().enumerate() {
        for (slot, (provider, model, rate, weight)) in MODELS.into_iter().enumerate() {
            let wave = ((index * (slot + 3) + slot * 5) % 11) as u64;
            if wave < 3 {
                continue;
            }
            let unit = wave * weight * scale * 1_000;
            let totals = UsageTokenTotals {
                uncached_input_tokens: unit,
                cached_input_tokens: unit * 12,
                cache_creation_tokens: unit,
                output_tokens: unit / 2,
                reasoning_tokens: unit / 8,
            };
            let cost = rate.map_or(0.0, |rate| rate * totals.processed() as f64 / 1e6);
            buckets.push(UsageBucket {
                day: day.clone(),
                hour_start: hour_start.clone(),
                provider,
                model: model.into(),
                source_path: None,
                totals,
                cost_usd: cost,
                cache_savings_usd: cost * 1.8,
                category_cost_usd: rate.map(|_| UsageCategoryCost {
                    input: cost * 0.12,
                    cache_read: cost * 0.38,
                    cache_write: cost * 0.2,
                    output: cost * 0.3,
                }),
                fast_cost_usd: None,
                ultrafast_cost_usd: None,
                speed_premium_usd: None,
                cost_source: if rate.is_some() {
                    UsageCostSource::ModelPriced
                } else {
                    UsageCostSource::Unpriced
                },
                records: wave,
                unpriced_records: if rate.is_some() { 0 } else { wave },
                unpriced_tokens: Some(if rate.is_some() {
                    0
                } else {
                    totals.processed()
                }),
                sessions: 1,
            });
        }
    }
    let source = |provider: UsageProviderKind| UsageSource {
        fingerprint: UsageSourceFingerprint {
            host_id: environment.as_str().into(),
            provider,
            resolved_home_path: format!("/home/dev/.{}", provider.as_str()),
            volume_id: "1:1".into(),
            physical_source_id: None,
        },
        status: UsageSourceStatus::Ok,
        scanned_files: 42,
        skipped_files: 0,
        malformed_records: 0,
        distinct_sessions: scale * 7,
        message: None,
        refreshing: None,
    };
    UsageSummary {
        contract_version: USAGE_CONTRACT_VERSION,
        read_at: format::iso(chrono::Utc::now()),
        time_zone: window.time_zone.clone(),
        since_day: window.since_day.clone(),
        until_day: window.until_day.clone(),
        buckets,
        sources: vec![
            source(UsageProviderKind::Claude),
            source(UsageProviderKind::Codex),
        ],
        pricing: UsagePricing {
            status: UsagePricingStatus::Fresh,
            source: "demo".into(),
            fetched_at: None,
            known_models: 3,
        },
        scan_duration_ms: 12,
        model_filter: None,
        access_requests: Vec::new(),
    }
}

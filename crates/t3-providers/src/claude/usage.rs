//! Claude usage reports: message `usage` → context-window fill, and `rate_limit_event` → usage
//! windows. Ports `claudeProviderTurnTokenUsage` / `mergeClaudeStreamUsage`
//! (`ClaudeAdapterV2.ts`) and `claudeRateLimitEventToUpdate` (`claudeUsageLimits.ts`).

use serde_json::Value;

use crate::events::{TokenUsage, UsageWindow, UsageWindowKind};
use crate::models::{UsageProbe, UsageUnavailableReason};

const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;

/// A usage count as the SDK reports it: finite and non-negative, else absent.
fn count(value: &Value) -> Option<u64> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n.round() as u64)
}

/// The context a request ran with: input including cache reads and writes.
fn input_tokens(sample: &Value) -> u64 {
    [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .map(|key| count(&sample[key]).unwrap_or(0))
    .sum()
}

/// How long the prompt cache lives: the 1-hour tier when any 1-hour write happened, else 5 minutes.
fn prompt_cache_ttl_ms(cache_creation: &Value) -> Option<u64> {
    if count(&cache_creation["ephemeral_1h_input_tokens"]).unwrap_or(0) > 0 {
        Some(60 * 60_000)
    } else if count(&cache_creation["ephemeral_5m_input_tokens"]).unwrap_or(0) > 0 {
        Some(5 * 60_000)
    } else {
        None
    }
}

/// `claudeProviderTurnTokenUsage`: `None` for a placeholder without input, which measures nothing.
pub fn token_usage(usage: &Value, max_tokens: Option<u64>) -> Option<TokenUsage> {
    // After an advisor call the response totals can count the same context twice, so the last
    // `message` iteration is the sample.
    let sample = usage["iterations"]
        .as_array()
        .and_then(|iterations| iterations.iter().rfind(|it| it["type"] == "message"))
        .unwrap_or(usage);
    let input = input_tokens(sample);
    if input == 0 {
        return None;
    }
    let output = count(&sample["output_tokens"]).unwrap_or(0);
    Some(TokenUsage {
        used_tokens: input + output,
        max_tokens,
        input_tokens: input,
        cached_input_tokens: count(&sample["cache_read_input_tokens"]).unwrap_or(0),
        output_tokens: output,
        reasoning_output_tokens: 0,
        prompt_cache_ttl_ms: prompt_cache_ttl_ms(&usage["cache_creation"]),
    })
}

/// `mergeClaudeStreamUsage`: `message_delta` usage is cumulative per message; a null or absent
/// field keeps the `message_start` value.
pub fn merge_stream_usage(current: &Value, delta: &Value) -> Value {
    let mut merged = current.clone();
    let Some(object) = merged.as_object_mut() else {
        return delta.clone();
    };
    if !delta["iterations"].is_null() {
        object.insert("iterations".into(), delta["iterations"].clone());
    }
    for key in [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ] {
        if let Some(n) = count(&delta[key]) {
            object.insert(key.into(), n.into());
        }
    }
    merged
}

/// `rate_limit_event.rate_limit_info`: `five_hour` and `seven_day` map to the Session and Weekly
/// rows; stream utilization is 0–1. Other buckets are dropped (T3 only names the overage bucket
/// from a probe it makes).
pub fn rate_limit_windows(info: &Value) -> Vec<UsageWindow> {
    let Some(utilization) = info["utilization"].as_f64().filter(|u| u.is_finite()) else {
        return Vec::new();
    };
    let (id, kind, label, minutes) = match info["rateLimitType"].as_str() {
        Some("five_hour") => (
            "five_hour",
            UsageWindowKind::Session,
            "Session",
            SESSION_MINS,
        ),
        Some("seven_day") => ("seven_day", UsageWindowKind::Weekly, "Weekly", WEEK_MINS),
        _ => return Vec::new(),
    };
    vec![UsageWindow {
        id: id.into(),
        kind,
        label: label.into(),
        used_percent: (utilization * 100.0).clamp(0.0, 100.0),
        resets_at_epoch_secs: info["resetsAt"]
            .as_f64()
            .filter(|t| *t > 0.0)
            .map(|t| t as i64),
        window_duration_mins: Some(minutes),
    }]
}

/// A `get_usage` window's reset: an ISO time, as epoch seconds.
fn iso_epoch(value: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|at| at.timestamp())
        .filter(|secs| *secs > 0)
}

fn percent(used: &Value, limit: &Value) -> Option<f64> {
    let (used, limit) = (used.as_f64()?, limit.as_f64()?);
    (used >= 0.0 && limit > 0.0 && (used / limit).is_finite())
        .then(|| (used / limit * 100.0).clamp(0.0, 100.0))
}

/// The Monthly spend window: the spend budget when enabled and in one currency and scale,
/// else the extra-usage credits (`readSpendPercent`).
fn spend_percent(rate_limits: &Value) -> Option<f64> {
    let spend = &rate_limits["spend"];
    let (used, limit) = (&spend["used"], &spend["limit"]);
    let same_scale = used["currency"]
        .as_str()
        .is_some_and(|c| !c.trim().is_empty())
        && used["currency"].as_str().map(str::trim) == limit["currency"].as_str().map(str::trim)
        && used["exponent"] == limit["exponent"];
    if spend["enabled"] == true
        && same_scale
        && let Some(percent) = percent(&used["amount_minor"], &limit["amount_minor"])
    {
        return Some(percent);
    }
    let extra = &rate_limits["extra_usage"];
    if extra["is_enabled"] != true {
        return None;
    }
    percent(&extra["used_credits"], &extra["monthly_limit"]).or_else(|| {
        extra["utilization"]
            .as_f64()
            .filter(|u| u.is_finite() && *u >= 0.0)
            .map(|u| u.clamp(0.0, 100.0))
    })
}

fn scope_token(name: &str) -> String {
    let mut token = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            token.push(c);
        } else if !token.ends_with('_') {
            token.push('_');
        }
    }
    token
}

/// `claudeUsageResponseToLimits`: the CLI's `get_usage` answer as usage windows (percentages are
/// already 0–100; windows sort by kind, then id, as `makeUsageLimits` does).
pub fn usage_response(response: &Value) -> UsageProbe {
    let rate_limits = &response["rate_limits"];
    if response["rate_limits_available"] != true || !rate_limits.is_object() {
        return UsageProbe::Unavailable {
            reason: if response["rate_limits_available"] == true {
                UsageUnavailableReason::ProbeFailed
            } else {
                UsageUnavailableReason::Unsupported
            },
            message: None,
        };
    }
    let mut windows = Vec::new();
    for (id, kind, label, minutes) in [
        (
            "five_hour",
            UsageWindowKind::Session,
            "Session",
            SESSION_MINS,
        ),
        ("seven_day", UsageWindowKind::Weekly, "Weekly", WEEK_MINS),
    ] {
        let window = &rate_limits[id];
        if let Some(used) = window["utilization"].as_f64().filter(|u| u.is_finite()) {
            windows.push(UsageWindow {
                id: id.into(),
                kind,
                label: label.into(),
                used_percent: used.clamp(0.0, 100.0),
                resets_at_epoch_secs: iso_epoch(&window["resets_at"]),
                window_duration_mins: Some(minutes),
            });
        }
    }
    for entry in rate_limits["model_scoped"].as_array().into_iter().flatten() {
        let (Some(name), Some(used)) = (
            entry["display_name"].as_str(),
            entry["utilization"].as_f64().filter(|u| u.is_finite()),
        ) else {
            continue;
        };
        windows.push(UsageWindow {
            id: format!("seven_day_{}", scope_token(name)),
            kind: UsageWindowKind::Weekly,
            label: format!("Weekly · {name}"),
            used_percent: used.clamp(0.0, 100.0),
            resets_at_epoch_secs: iso_epoch(&entry["resets_at"]),
            window_duration_mins: Some(WEEK_MINS),
        });
    }
    if let Some(used) = spend_percent(rate_limits) {
        windows.push(UsageWindow {
            id: "monthly_spend".into(),
            kind: UsageWindowKind::Monthly,
            label: "Monthly spend".into(),
            used_percent: used,
            resets_at_epoch_secs: None,
            window_duration_mins: None,
        });
    }
    let kind_order = |kind: UsageWindowKind| match kind {
        UsageWindowKind::Session => 0,
        UsageWindowKind::Weekly => 1,
        UsageWindowKind::Monthly => 2,
        UsageWindowKind::Other => 3,
    };
    windows.sort_by(|a, b| {
        kind_order(a.kind)
            .cmp(&kind_order(b.kind))
            .then_with(|| a.id.cmp(&b.id))
    });
    let extra = &rate_limits["extra_usage"];
    UsageProbe::Windows {
        windows,
        zero_spend_cap: extra["is_enabled"] == true && extra["monthly_limit"].as_f64() == Some(0.0),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_usage_answer_becomes_session_and_weekly_windows() {
        // The shape the CLI answers `get_usage` with (captured from a real `claude`).
        let probe = usage_response(&json!({
        "subscription_type": "pro", "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {"utilization": 71, "resets_at": "2026-12-02T12:00:00.802050+00:00"},
            "seven_day": {"utilization": 10, "resets_at": "2026-12-09T07:00:00.802068+00:00"},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": false, "monthly_limit": null},
            "spend": {"used": {"amount_minor": 0, "currency": "USD", "exponent": 2},
                      "limit": null, "enabled": false}
        }}));
        let UsageProbe::Windows {
            windows,
            zero_spend_cap,
        } = probe
        else {
            panic!("{probe:?}")
        };
        assert!(!zero_spend_cap);
        let summary: Vec<_> = windows
            .iter()
            .map(|w| {
                (
                    w.id.as_str(),
                    w.used_percent,
                    w.resets_at_epoch_secs,
                    w.window_duration_mins,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("five_hour", 71.0, Some(1_796_212_800), Some(300)),
                ("seven_day", 10.0, Some(1_796_799_600), Some(10_080)),
            ]
        );
    }

    #[test]
    fn model_scoped_weekly_limits_and_the_spend_budget_add_windows() {
        let probe = usage_response(&json!({
        "rate_limits_available": true,
        "rate_limits": {
            "five_hour": {"utilization": 5},
            "model_scoped": [{"display_name": "Fable 5", "utilization": 33.5,
                              "resets_at": "2026-12-09T00:00:00+00:00"}],
            "spend": {"enabled": true,
                      "used": {"amount_minor": 2500, "currency": "USD", "exponent": 2},
                      "limit": {"amount_minor": 10000, "currency": "USD", "exponent": 2}},
            "extra_usage": {"is_enabled": true, "monthly_limit": 0}
        }}));
        let UsageProbe::Windows {
            windows,
            zero_spend_cap,
        } = probe
        else {
            panic!("{probe:?}")
        };
        assert!(zero_spend_cap);
        let ids: Vec<_> = windows
            .iter()
            .map(|w| (w.id.as_str(), w.label.as_str()))
            .collect();
        assert_eq!(
            ids,
            [
                ("five_hour", "Session"),
                ("seven_day_fable_5_", "Weekly · Fable 5"),
                ("monthly_spend", "Monthly spend"),
            ]
        );
        assert_eq!(windows[2].used_percent, 25.0);
    }

    #[test]
    fn an_account_without_windows_is_unsupported() {
        assert_eq!(
            usage_response(&json!({"rate_limits_available": false})),
            UsageProbe::Unavailable {
                reason: UsageUnavailableReason::Unsupported,
                message: None
            }
        );
        assert_eq!(
            usage_response(&json!({"rate_limits_available": true})),
            UsageProbe::Unavailable {
                reason: UsageUnavailableReason::ProbeFailed,
                message: None
            }
        );
    }

    #[test]
    fn input_includes_cache_reads_and_writes() {
        let usage = token_usage(
            &json!({"input_tokens": 3, "cache_creation_input_tokens": 2338,
                    "cache_read_input_tokens": 9455, "output_tokens": 6,
                    "cache_creation": {"ephemeral_1h_input_tokens": 2338, "ephemeral_5m_input_tokens": 0}}),
            Some(200_000),
        )
        .unwrap();
        assert_eq!(usage.used_tokens, 3 + 2338 + 9455 + 6);
        assert_eq!(usage.input_tokens, 11_796);
        assert_eq!(usage.cached_input_tokens, 9455);
        assert_eq!(usage.output_tokens, 6);
        assert_eq!(usage.max_tokens, Some(200_000));
        assert_eq!(usage.prompt_cache_ttl_ms, Some(3_600_000));
    }

    #[test]
    fn a_usage_without_input_measures_nothing() {
        assert_eq!(token_usage(&json!({"output_tokens": 5}), None), None);
    }

    #[test]
    fn the_last_message_iteration_is_the_sample() {
        let usage = token_usage(
            &json!({"input_tokens": 900, "output_tokens": 900, "iterations": [
                {"type": "message", "input_tokens": 10, "output_tokens": 1},
                {"type": "advisor_message", "input_tokens": 500, "output_tokens": 50},
                {"type": "message", "input_tokens": 20, "output_tokens": 2}]}),
            None,
        )
        .unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (20, 2));
    }

    #[test]
    fn a_stream_delta_keeps_the_start_values_it_does_not_report() {
        let merged = merge_stream_usage(
            &json!({"input_tokens": 3, "cache_read_input_tokens": 100, "output_tokens": 8}),
            &json!({"input_tokens": null, "output_tokens": 40}),
        );
        assert_eq!(merged["input_tokens"], 3);
        assert_eq!(merged["cache_read_input_tokens"], 100);
        assert_eq!(merged["output_tokens"], 40);
    }

    #[test]
    fn rate_limit_events_name_the_session_and_weekly_windows() {
        let session = rate_limit_windows(&json!({
            "status": "allowed_warning", "rateLimitType": "five_hour",
            "utilization": 0.42, "resetsAt": 1_790_000_000
        }));
        assert_eq!(session.len(), 1);
        assert_eq!(session[0].id, "five_hour");
        assert_eq!(session[0].label, "Session");
        assert_eq!(session[0].kind, UsageWindowKind::Session);
        assert!((session[0].used_percent - 42.0).abs() < 1e-9);
        assert_eq!(session[0].resets_at_epoch_secs, Some(1_790_000_000));
        assert_eq!(session[0].window_duration_mins, Some(300));
        let weekly = rate_limit_windows(&json!({"rateLimitType": "seven_day", "utilization": 1.7}));
        assert_eq!(weekly[0].used_percent, 100.0);
        assert_eq!(weekly[0].window_duration_mins, Some(10_080));
    }

    #[test]
    fn events_without_a_utilization_or_a_known_bucket_are_ignored() {
        assert!(rate_limit_windows(&json!({"status": "allowed"})).is_empty());
        assert!(
            rate_limit_windows(&json!({"rateLimitType": "seven_day_opus", "utilization": 0.1}))
                .is_empty()
        );
    }
}

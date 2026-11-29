//! Codex rate limits → usage windows (`codexUsageLimits.ts`: `codexRateLimitsToWindows`).

use serde_json::Value;

use crate::events::{UsageWindow, UsageWindowKind};

const SESSION_MINS: u64 = 5 * 60;
const WEEK_MINS: u64 = 7 * 24 * 60;
const MONTH_MINS: u64 = 30 * 24 * 60;

/// The windows a `RateLimitSnapshot` (`account/rateLimits/updated.rateLimits`) describes.
/// `primary` / `secondary` are positions: without a window length, paid plans use 5-hour /
/// weekly windows and Free/Go plans monthly.
pub fn usage_windows(snapshot: &Value) -> Vec<UsageWindow> {
    // Model-specific limits stay out of the main allowance rows; older CLIs omit limit ids.
    if let Some(limit_id) = snapshot["limitId"].as_str()
        && limit_id != "codex"
    {
        return Vec::new();
    }
    let monthly_plan = matches!(snapshot["planType"].as_str(), Some("free" | "go"));
    let mut windows = Vec::new();
    for (id, fallback) in [
        (
            "primary",
            if monthly_plan {
                MONTH_MINS
            } else {
                SESSION_MINS
            },
        ),
        ("secondary", WEEK_MINS),
    ] {
        let window = &snapshot[id];
        let Some(used) = window["usedPercent"].as_f64().filter(|p| p.is_finite()) else {
            continue;
        };
        let minutes = window["windowDurationMins"].as_u64().unwrap_or(fallback);
        let kind = kind_for(minutes);
        windows.push(UsageWindow {
            id: id.to_string(),
            kind,
            label: label_for(kind).to_string(),
            used_percent: used.clamp(0.0, 100.0),
            resets_at_epoch_secs: window["resetsAt"].as_i64().filter(|t| *t > 0),
            window_duration_mins: Some(minutes),
        });
    }
    let individual = &snapshot["individualLimit"];
    if let Some(remaining) = individual["remainingPercent"]
        .as_f64()
        .filter(|p| p.is_finite())
    {
        windows.push(UsageWindow {
            id: "individual".into(),
            kind: UsageWindowKind::Monthly,
            label: "Monthly credit limit".into(),
            used_percent: (100.0 - remaining).clamp(0.0, 100.0),
            resets_at_epoch_secs: individual["resetsAt"].as_i64().filter(|t| *t > 0),
            window_duration_mins: None,
        });
    }
    windows
}

fn kind_for(minutes: u64) -> UsageWindowKind {
    if minutes >= MONTH_MINS {
        UsageWindowKind::Monthly
    } else if minutes >= WEEK_MINS {
        UsageWindowKind::Weekly
    } else {
        UsageWindowKind::Session
    }
}

fn label_for(kind: UsageWindowKind) -> &'static str {
    match kind {
        UsageWindowKind::Session => "Session",
        UsageWindowKind::Weekly => "Weekly",
        _ => "Monthly",
    }
}

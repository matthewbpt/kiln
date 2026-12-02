//! `model/list` and rate-limit mapping, from the shapes Codex 0.172 sends.

use kiln_providers::codex::models::listed_models;
use kiln_providers::codex::usage::usage_windows;
use kiln_providers::events::UsageWindowKind;
use serde_json::json;

#[test]
fn model_list_becomes_models_with_effort_and_tier_options() {
    let page = json!({"data": [{
        "id": "gpt-6-astra", "model": "gpt-6-astra", "displayName": "GPT-6 Astra", "isDefault": true,
        "defaultReasoningEffort": "high",
        "supportedReasoningEfforts": [
            {"reasoningEffort": "low", "description": ""},
            {"reasoningEffort": "medium", "description": ""},
            {"reasoningEffort": "high", "description": ""}],
        "additionalSpeedTiers": ["fast"],
    }, {
        "id": "gpt-6-luna", "model": "gpt-6-luna", "displayName": " ", "isDefault": false,
        "defaultReasoningEffort": "medium",
        "supportedReasoningEfforts": [{"reasoningEffort": "medium", "description": ""}],
    }], "nextCursor": null});
    let models = listed_models(&page);
    let json = serde_json::to_value(&models).unwrap();
    assert_eq!(
        json[0],
        json!({
            "slug": "gpt-6-astra", "name": "GPT-6 Astra", "isCustom": false, "isDefault": true,
            "capabilities": {"optionDescriptors": [
                {"type": "select", "id": "reasoningEffort", "label": "Reasoning",
                 "options": [{"id": "low", "label": "Low"},
                             {"id": "medium", "label": "Medium", "isDefault": true},
                             {"id": "high", "label": "High"}],
                 "currentValue": "medium"},
                {"type": "select", "id": "serviceTier", "label": "Service Tier",
                 "options": [{"id": "default", "label": "Standard", "isDefault": true},
                             {"id": "fast", "label": "Fast"}],
                 "currentValue": "default"},
            ]}
        })
    );
    // A blank display name falls back to the slug; no tiers means no tier option.
    assert_eq!(json[1]["name"], "gpt-6-luna");
    assert_eq!(json[1].get("isDefault"), None);
    assert_eq!(
        json[1]["capabilities"]["optionDescriptors"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn rate_limits_become_session_and_weekly_windows() {
    let windows = usage_windows(&json!({
        "limitId": "codex", "planType": "plus",
        "primary": {"usedPercent": 41.5, "windowDurationMins": 300, "resetsAt": 1790000000},
        "secondary": {"usedPercent": 120.0, "windowDurationMins": null, "resetsAt": null},
        "individualLimit": null,
    }));
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].id, "primary");
    assert_eq!(windows[0].kind, UsageWindowKind::Session);
    assert_eq!(windows[0].label, "Session");
    assert_eq!(windows[0].used_percent, 41.5);
    assert_eq!(windows[0].resets_at_epoch_secs, Some(1790000000));
    assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
    // Clamped, and the weekly fallback length applies.
    assert_eq!(windows[1].used_percent, 100.0);
    assert_eq!(windows[1].window_duration_mins, Some(7 * 24 * 60));
}

#[test]
fn free_plans_are_monthly_and_model_specific_limits_are_skipped() {
    let free = usage_windows(&json!({"planType": "free", "primary": {"usedPercent": 10.0}}));
    assert_eq!(free[0].kind, UsageWindowKind::Monthly);
    assert!(
        usage_windows(&json!({"limitId": "codex_other", "primary": {"usedPercent": 10.0}}))
            .is_empty()
    );
    // The empty snapshots Codex sends before any usage produce nothing.
    assert!(
        usage_windows(&json!({"limitId": "codex", "primary": null, "secondary": null})).is_empty()
    );
}

use chrono::TimeZone as _;
use kiln_client::usage::{Period, Reading, UsageFailure};
use kiln_protocol::usage::{UsageSummary, UsageSummaryInput};
use serde_json::{Value, json};

use super::*;
use crate::model::catalog::Catalog;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 10, 15, 30, 0).unwrap()
}

fn environment(id: &str, label: &str, providers: &[Value]) -> PageEnvironment {
    PageEnvironment {
        id: EnvironmentId::new(id),
        label: label.into(),
        connection: ConnectionState::Connected,
        providers: Catalog::from_wire(providers).instances().to_vec(),
    }
}

fn two() -> Vec<PageEnvironment> {
    vec![
        environment("a", "Laptop", &[]),
        environment("b", "Box", &[]),
    ]
}

fn bucket(day: &str, provider: &str, model: &str, cost: f64, unpriced: u64) -> Value {
    json!({
        "day": day, "provider": provider, "model": model,
        "totals": {"uncachedInputTokens": 100, "cachedInputTokens": 800,
                   "cacheCreationTokens": 0, "outputTokens": 100, "reasoningTokens": 0},
        "costUsd": cost, "cacheSavingsUsd": 0.5,
        "costSource": if unpriced > 0 { "unpriced" } else { "modelPriced" },
        "records": 2, "unpricedRecords": unpriced, "sessions": 1,
    })
}

fn summary(host: &str, window: &UsageSummaryInput, buckets: Vec<Value>) -> Reading {
    let source = |provider: &str| {
        json!({
            "fingerprint": {"hostId": host, "provider": provider,
                            "resolvedHomePath": "/home/dev/x", "volumeId": "1:2"},
            "status": "ok", "scannedFiles": 1, "skippedFiles": 0, "malformedRecords": 0,
            "distinctSessions": 3, "message": null,
        })
    };
    let summary: UsageSummary = serde_json::from_value(json!({
        "contractVersion": 6, "readAt": "2026-12-10T15:30:00.000Z",
        "timeZone": window.time_zone, "sinceDay": window.since_day,
        "untilDay": window.until_day, "buckets": buckets,
        "sources": [source("claude"), source("codex")],
        "pricing": {"status": "fresh", "source": "x", "fetchedAt": null, "knownModels": 1},
        "scanDurationMs": 1,
    }))
    .unwrap();
    Reading {
        summary: Some(Arc::new(summary)),
        ..Reading::default()
    }
}

/// A page on Cost with its window.
fn on_cost(environments: &[PageEnvironment]) -> (UsagePage, UsageSummaryInput) {
    let mut page = UsagePage::default();
    let command = page.set_metric(UsageMetric::Cost, environments, now(), "UTC");
    let Some(Command::ReadUsage { window, .. }) = command else {
        panic!("{command:?}");
    };
    (page, window)
}

fn answer(page: &mut UsagePage, window: &UsageSummaryInput) {
    let reading = summary(
        "a",
        window,
        vec![
            bucket("2026-12-09", "claude", "opus", 3.0, 0),
            bucket("2026-12-10", "codex", "gpt", 1.0, 0),
            bucket("2026-12-10", "codex", "preview", 0.0, 2),
        ],
    );
    page.apply_reading(EnvironmentId::new("a"), window, reading);
}

fn overview(page: &UsagePage, environments: &[PageEnvironment]) -> Overview {
    match page.view(environments).body {
        Body::Overview(overview) => *overview,
        body => panic!("{body:?}"),
    }
}

#[test]
fn it_opens_on_limits_and_asks_each_connected_environment_once() {
    let mut environments = two();
    environments[1].connection = ConnectionState::Connecting;
    let mut page = UsagePage::default();
    assert_eq!(
        page.show(&environments, now(), "UTC"),
        Some(Command::RefreshLimits {
            environment_ids: vec![EnvironmentId::new("a")],
            automatic: true
        })
    );
    assert_eq!(page.ask(&environments), None);
    environments[1].connection = ConnectionState::Connected;
    assert_eq!(
        page.ask(&environments),
        Some(Command::RefreshLimits {
            environment_ids: vec![EnvironmentId::new("b")],
            automatic: true
        })
    );
}

#[test]
fn refresh_reads_limits_for_real_and_is_busy_until_answered() {
    let environments = two();
    let mut page = UsagePage::default();
    let command = page.refresh(&environments, now(), "UTC");
    assert!(matches!(
        command,
        Some(Command::RefreshLimits {
            automatic: false,
            ..
        })
    ));
    assert!(page.view(&environments).refreshing);
    page.limits_read(&EnvironmentId::new("a"), false);
    page.limits_read(&EnvironmentId::new("b"), false);
    assert!(!page.view(&environments).refreshing);
}

#[test]
fn a_period_picks_the_window_and_cost_and_tokens_share_a_reading() {
    let environments = two();
    let (mut page, window) = on_cost(&environments);
    assert_eq!(window.since_day, "2026-11-11");
    assert_eq!(window.until_day, "2026-12-10");
    assert_eq!(
        page.set_metric(UsageMetric::Tokens, &environments, now(), "UTC"),
        None
    );
    let command = page.set_period(Period::Week, &environments, now(), "UTC");
    assert!(matches!(
        command,
        Some(Command::ReadUsage { ref window, refresh: false, .. }) if window.since_day == "2026-12-04"
    ));
    let view = page.view(&environments);
    assert_eq!(view.date_range.as_deref(), Some("Dec 4 to Dec 10"));
}

#[test]
fn the_overview_totals_providers_models_and_days() {
    let environments = vec![environment("a", "Laptop", &[])];
    let (mut page, window) = on_cost(&environments);
    assert_eq!(page.view(&environments).body, Body::Loading);
    answer(&mut page, &window);

    let shown = overview(&page, &environments);
    assert_eq!(shown.total, "$4.00");
    assert_eq!(shown.subtitle, "6 sessions · API estimate");
    assert_eq!(
        shown.unpriced.as_deref(),
        Some("API estimate excludes 33.3% unpriced records.")
    );
    assert_eq!(shown.providers[0].provider, UsageProviderKind::Claude);
    assert_eq!(shown.providers[0].value, "$3.00");
    assert_eq!(shown.providers[0].detail, "75.0% of cost · 1K tokens");
    assert_eq!(shown.chart.points.len(), 30);
    assert_eq!(
        shown.chart.series,
        vec![UsageProviderKind::Codex, UsageProviderKind::Claude]
    );
    assert_eq!(shown.chart.points[28].values, vec![0.0, 3.0]);
    assert_eq!(
        shown.chart.summary,
        "Cost per day for Codex, Claude Code. Highest: $3.00 on Dec 9."
    );
    let Table::Models(models) = &shown.table else {
        panic!()
    };
    assert_eq!(models.len(), 3);
    assert_eq!(models[2].cost, "Unpriced");
    assert_eq!(models[2].share, "");

    page.set_breakdown(Breakdown::Time);
    let Table::Time { heading, rows, .. } = overview(&page, &environments).table else {
        panic!()
    };
    assert_eq!(heading, "Day");
    assert_eq!(rows[0].label, "Dec 10");
    assert_eq!(rows[0].costs, vec!["$1.00", "$0.00"]);
    assert_eq!(
        rows[0].spoken,
        "Dec 10: Codex $1.00, Claude Code $0.00. Total $1.00, 2K tokens"
    );
}

#[test]
fn a_model_opens_its_own_detail_and_an_unpriced_one_charts_tokens() {
    let environments = vec![environment("a", "Laptop", &[])];
    let (mut page, window) = on_cost(&environments);
    answer(&mut page, &window);
    page.open_model(UsageProviderKind::Codex, "preview".into());
    let detail = overview(&page, &environments).model.unwrap();
    assert_eq!(detail.chart.metric, UsageMetric::Tokens);
    assert_eq!(detail.stats[0], ("Cost", "Unpriced".to_owned()));
    assert!(detail.footer.is_some());
    assert!(page.close_model());
    assert!(!page.close_model());
}

#[test]
fn hidden_providers_and_unselected_environments_leave_the_totals() {
    let environments = two();
    let (mut page, window) = on_cost(&environments);
    answer(&mut page, &window);
    page.apply_reading(
        EnvironmentId::new("b"),
        &window,
        summary(
            "b",
            &window,
            vec![bucket("2026-12-10", "claude", "opus", 10.0, 0)],
        ),
    );
    assert_eq!(overview(&page, &environments).total, "$14.00");
    page.toggle_provider(UsageProviderKind::Codex);
    assert_eq!(overview(&page, &environments).total, "$13.00");
    page.toggle_environment(&EnvironmentId::new("b"), &environments);
    let view = page.view(&environments);
    assert_eq!(view.environments_label, "Laptop");
    assert_eq!(overview(&page, &environments).total, "$3.00");
    page.toggle_environment(&EnvironmentId::new("a"), &environments);
    assert_eq!(
        page.view(&environments).body,
        Body::Message(vec!["Select an environment to see usage.".into()])
    );
}

#[test]
fn one_environment_scanning_makes_the_totals_partial_and_a_failed_one_is_named() {
    let environments = two();
    let (mut page, window) = on_cost(&environments);
    answer(&mut page, &window);
    let partial = overview(&page, &environments);
    assert_eq!(
        partial.notices,
        vec!["Totals are partial while selected environments scan."]
    );
    page.apply_reading(
        EnvironmentId::new("b"),
        &window,
        Reading {
            failure: Some(UsageFailure::NoAccess),
            ..Reading::default()
        },
    );
    assert_eq!(
        overview(&page, &environments).notices,
        vec!["Box: This connection does not have access to diagnostics and usage."]
    );
}

#[test]
fn when_every_read_fails_the_page_says_why() {
    let environments = vec![environment("a", "Laptop", &[])];
    let (mut page, window) = on_cost(&environments);
    page.apply_reading(
        EnvironmentId::new("a"),
        &window,
        Reading {
            failure: Some(UsageFailure::Failed),
            ..Reading::default()
        },
    );
    assert_eq!(
        page.view(&environments).body,
        Body::Message(vec!["This environment could not report usage.".into()])
    );
    assert_eq!(
        page.view(&[]).body,
        Body::Message(vec!["Connect an environment to see usage.".into()])
    );
}

#[test]
fn the_last_figures_stay_dimmed_while_a_new_period_loads() {
    let environments = vec![environment("a", "Laptop", &[])];
    let (mut page, window) = on_cost(&environments);
    answer(&mut page, &window);
    page.set_period(Period::Week, &environments, now(), "UTC");
    let shown = overview(&page, &environments);
    assert!(shown.dimmed);
    assert_eq!(shown.total, "$4.00");
    // An answer for the period left behind is ignored.
    answer(&mut page, &window);
    assert!(overview(&page, &environments).dimmed);
}

fn claude(email: Option<&str>, checked: &str, used: f64) -> Value {
    json!({
        "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
        "enabled": true, "installed": true,
        "auth": email.map_or_else(|| json!({}), |email| json!({"email": email})),
        "usageLimits": {"checkedAt": checked, "windows": [
            {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": used}
        ]},
    })
}

#[test]
fn limits_group_one_account_across_environments_and_take_the_freshest() {
    let environments = vec![
        environment(
            "a",
            "Laptop",
            &[claude(Some("Dev@x.io"), "2026-12-10T15:00:00Z", 10.0)],
        ),
        environment(
            "b",
            "Box",
            &[claude(Some("dev@x.io"), "2026-12-10T15:20:00Z", 40.0)],
        ),
        environment("c", "Other", &[claude(None, "2026-12-10T15:00:00Z", 5.0)]),
    ];
    let page = UsagePage::default();
    let Body::Limits(limits) = page.view(&environments).body else {
        panic!()
    };
    assert_eq!(limits.accounts.len(), 2);
    assert_eq!(limits.accounts[0].subtitle, "dev@x.io · Laptop, Box");
    assert_eq!(limits.accounts[0].windows[0].used_percent, 40.0);
    assert_eq!(limits.accounts[1].subtitle, "Other");
}

#[test]
fn limits_say_when_none_are_reported_and_why_they_cannot_be_read() {
    let page = UsagePage::default();
    let none = page.view(&two()).body;
    assert_eq!(
        none,
        Body::Limits(LimitsView {
            accounts: Vec::new(),
            empty: Some("No provider on the selected environments reports subscription limits."),
        })
    );
    let mut provider = claude(None, "2026-12-10T15:00:00Z", 0.0);
    provider["usageLimits"] = json!({"checkedAt": "2026-12-10T15:00:00Z", "windows": [],
        "unavailable": {"reason": "probeFailed", "message": "Sign in again."}});
    let environments = vec![environment("a", "Laptop", &[provider])];
    let Body::Limits(limits) = page.view(&environments).body else {
        panic!()
    };
    assert_eq!(limits.accounts[0].notice.as_deref(), Some("Sign in again."));
}

#[test]
fn preferences_survive_a_round_trip_and_junk() {
    let prefs = UsagePagePreferences {
        metric: UsageMetric::Tokens,
        period: Period::Quarter,
        hidden_providers: [UsageProviderKind::Grok].into(),
    };
    assert_eq!(UsagePagePreferences::from_json(&prefs.to_json()), prefs);
    assert_eq!(
        UsagePagePreferences::from_json(&json!({"metric": 3, "windowDays": 12})),
        UsagePagePreferences::default()
    );
}

#[test]
fn an_environment_reselected_after_a_refresh_is_read_again() {
    let environments = two();
    let (mut page, _) = on_cost(&environments);
    page.set_period(Period::Day, &environments, now(), "UTC");
    let b = EnvironmentId::new("b");
    page.toggle_environment(&b, &environments);
    let later = now() + chrono::Duration::minutes(2);
    page.refresh(&environments, later, "UTC");
    assert!(matches!(
        page.toggle_environment(&b, &environments),
        Some(Command::ReadUsage { environment_ids, .. }) if environment_ids == [b.clone()]
    ));
}

#[test]
fn provisional_figures_are_called_partial() {
    let environments = vec![environment("a", "Laptop", &[])];
    let (mut page, window) = on_cost(&environments);
    let mut reading = summary("a", &window, Vec::new());
    let mut provisional = (**reading.summary.as_ref().unwrap()).clone();
    provisional.sources[0].refreshing = Some(true);
    reading.summary = Some(Arc::new(provisional));
    reading.pending = true;
    page.apply_reading(EnvironmentId::new("a"), &window, reading);
    assert!(
        overview(&page, &environments)
            .notices
            .contains(&"Totals are partial while selected environments scan.".to_owned())
    );
}

#[test]
fn an_automatic_limits_read_does_not_end_a_manual_one() {
    let environments = vec![environment("a", "Laptop", &[])];
    let mut page = UsagePage::default();
    page.refresh(&environments, now(), "UTC");
    page.limits_read(&EnvironmentId::new("a"), true);
    assert!(page.view(&environments).refreshing);
    page.limits_read(&EnvironmentId::new("a"), false);
    assert!(!page.view(&environments).refreshing);
}

#[test]
fn a_window_past_its_reset_shows_what_was_read() {
    let mut provider = claude(None, "2026-12-10T15:00:00Z", 40.0);
    provider["usageLimits"]["windows"][0]["resetsAt"] = json!("2026-12-10T15:10:00Z");
    let environments = vec![environment("a", "Laptop", &[provider])];
    let Body::Limits(limits) = UsagePage::default().view(&environments).body else {
        panic!()
    };
    assert_eq!(limits.accounts[0].windows[0].used_percent, 40.0);
}

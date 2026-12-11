//! Usage merging and wording (cases from T3's `usageMerge.test.ts` and `usageFormat.test.ts`),
//! decoding a real server's summary, and the order of reads against a scripted session
//! (`usage.test.ts`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::DateTime;
use kiln_client::usage::format;
use kiln_client::usage::merge::{ContractMismatch, EnvironmentUsage, MergedUsage, merge_usage};
use kiln_client::usage::{
    CallFailed, Period, ReadMode, Reading, UsageFailure, UsageRpc, UsageStore, session_grants,
    window,
};
use kiln_protocol::auth::{AuthScope, AuthSessionState};
use kiln_protocol::usage::{UsageSource, UsageSummary};
use serde_json::{Value, json};

fn bucket() -> Value {
    json!({"day": "2026-08-07", "provider": "claude", "model": "claude-fable-5",
           "totals": {"uncachedInputTokens": 100, "cachedInputTokens": 1000,
                      "cacheCreationTokens": 10, "outputTokens": 50, "reasoningTokens": 0},
           "costUsd": 10.0, "cacheSavingsUsd": 2.0, "costSource": "modelPriced",
           "records": 5, "unpricedRecords": 0, "sessions": 1})
}

fn with(mut value: Value, fields: Value) -> Value {
    for (key, field) in fields.as_object().unwrap() {
        value[key] = field.clone();
    }
    value
}

fn source(provider: &str, host: &str, path: &str) -> Value {
    json!({"fingerprint": {"hostId": host, "provider": provider, "resolvedHomePath": path,
                           "volumeId": format!("vol-{host}")},
           "status": "ok", "scannedFiles": 1, "skippedFiles": 0, "malformedRecords": 0,
           "distinctSessions": 1, "message": null})
}

fn raw(buckets: Vec<Value>, sources: Vec<Value>) -> Value {
    json!({"contractVersion": 6, "readAt": "2026-08-07T00:00:00.000Z", "timeZone": "UTC",
           "sinceDay": "2026-08-01", "untilDay": "2026-08-31",
           "buckets": buckets, "sources": sources,
           "pricing": {"status": "fresh", "source": "litellm", "fetchedAt": null,
                       "knownModels": 10},
           "scanDurationMs": 1})
}

fn summary(buckets: Vec<Value>, sources: Vec<Value>) -> UsageSummary {
    serde_json::from_value(raw(buckets, sources)).unwrap()
}

fn merge(environments: &[(&str, &UsageSummary)]) -> MergedUsage {
    let environments: Vec<_> = environments
        .iter()
        .map(|(id, summary)| EnvironmentUsage {
            environment_id: id,
            label: id,
            summary,
        })
        .collect();
    merge_usage(&environments)
}

const CLAUDE: [&str; 3] = ["claude", "mac", "/home/theo/.claude"];

fn claude() -> Value {
    source(CLAUDE[0], CLAUDE[1], CLAUDE[2])
}

#[test]
fn a_shared_transcript_directory_counts_once() {
    let a = summary(vec![bucket()], vec![claude()]);
    let merged = merge(&[("env-a", &a), ("env-b", &a)]);
    assert_eq!(
        (merged.cost_usd, merged.records, merged.sessions),
        (10.0, 5, 1)
    );
    assert_eq!(merged.duplicate_sources, ["env-b: /home/theo/.claude"]);
    assert_eq!(merged.contributing_environments, ["env-a"]);

    // Only the duplicated provider is dropped.
    let codex = with(
        bucket(),
        json!({"provider": "codex", "model": "gpt", "costUsd": 4.0}),
    );
    let b = summary(
        vec![bucket(), codex],
        vec![claude(), source("codex", "mac", "/home/theo/.codex")],
    );
    let merged = merge(&[("env-a", &a), ("env-b", &b)]);
    assert_eq!((merged.cost_usd, merged.sessions), (14.0, 2));
    assert_eq!(merged.providers.len(), 2);
    assert!(merged.providers.iter().all(|p| p.sessions == 1));
}

#[test]
fn overlapping_roots_count_once_and_unique_ones_stay() {
    let usage = |path: &str, cost: f64| {
        with(
            bucket(),
            json!({"provider": "opencode", "sourcePath": path, "costUsd": cost}),
        )
    };
    let root = |path: &str| source("opencode", "host", path);
    let a = summary(
        vec![usage("/shared", 10.0), usage("/a", 2.0)],
        vec![root("/shared"), root("/a")],
    );
    let b = summary(
        vec![usage("/shared", 10.0), usage("/b", 3.0)],
        vec![root("/shared"), root("/b")],
    );
    let merged = merge(&[("env-a", &a), ("env-b", &b)]);
    assert_eq!((merged.cost_usd, merged.sessions), (15.0, 3));
}

#[test]
fn the_newest_complete_scan_of_a_directory_counts() {
    let old = summary(
        vec![with(bucket(), json!({"costUsd": 4.0, "records": 2}))],
        vec![claude()],
    );
    let mut new = summary(vec![bucket()], vec![claude()]);
    new.read_at = "2026-08-07T01:00:00.000Z".into();
    for order in [
        [("env-a", &old), ("env-b", &new)],
        [("env-b", &new), ("env-a", &old)],
    ] {
        let merged = merge(&order);
        assert_eq!((merged.cost_usd, merged.records), (10.0, 5));
        assert_eq!(merged.contributing_environments, ["env-b"]);
        assert_eq!(merged.duplicate_sources, ["env-a: /home/theo/.claude"]);
    }

    // A complete scan beats a newer partial one.
    let partial_source = with(claude(), json!({"status": "partial"}));
    let mut partial = summary(
        vec![with(bucket(), json!({"costUsd": 4.0, "records": 2}))],
        vec![partial_source],
    );
    partial.read_at = "2026-08-07T01:00:00.000Z".into();
    let complete = summary(vec![bucket()], vec![claude()]);
    let merged = merge(&[("new", &partial), ("old", &complete)]);
    assert_eq!(merged.cost_usd, 10.0);
    assert_eq!(merged.contributing_environments, ["old"]);
    assert_eq!(merge(&[("new", &partial)]).cost_usd, 4.0);
}

#[test]
fn cells_only_a_later_partial_scan_has_are_added() {
    let mut complete = summary(vec![bucket()], vec![claude()]);
    complete.contract_version = 4;
    let cell = |day: &str, cost: f64, records: u64| {
        with(
            bucket(),
            json!({"day": day, "sourcePath": CLAUDE[2], "costUsd": cost, "records": records}),
        )
    };
    let mut partial = summary(
        vec![cell("2026-08-07", 4.0, 2), cell("2026-08-08", 3.0, 1)],
        vec![with(
            claude(),
            json!({"status": "partial", "distinctSessions": 2}),
        )],
    );
    partial.read_at = "2026-08-08T01:00:00.000Z".into();
    let merged = merge(&[("old", &complete), ("new", &partial)]);
    assert_eq!(
        (merged.cost_usd, merged.records, merged.sessions),
        (13.0, 6, 2)
    );
    let daily: Vec<_> = merged
        .daily
        .iter()
        .map(|d| (d.day.as_str(), d.cost_usd))
        .collect();
    assert_eq!(daily, [("2026-08-07", 10.0), ("2026-08-08", 3.0)]);
    assert_eq!(merged.duplicate_sources, ["new: /home/theo/.claude"]);

    // Under another model filter its cells are not missing ones.
    partial.model_filter = Some(json!({"exclude": [{"model": "claude-fable-5"}]}));
    assert_eq!(
        merge(&[("old", &complete), ("new", &partial)]).cost_usd,
        10.0
    );
}

#[test]
fn other_contract_versions_are_left_out_and_named() {
    let a = summary(vec![bucket()], vec![source("claude", "mac", "/a")]);
    let mut b = summary(vec![bucket()], vec![source("claude", "linux", "/b")]);
    b.contract_version = 3;
    let mut c = summary(vec![bucket()], vec![source("claude", "other", "/c")]);
    c.contract_version = 7;
    let merged = merge(&[("env-a", &a), ("env-b", &b), ("env-c", &c)]);
    assert_eq!(merged.cost_usd, 10.0);
    assert_eq!(
        merged.contract_mismatches,
        [
            ("env-b".to_owned(), ContractMismatch::ServerBehind),
            ("env-c".to_owned(), ContractMismatch::ClientBehind)
        ]
    );
    assert_eq!(
        format::contract_mismatch("Mini", ContractMismatch::ServerBehind),
        "Mini runs an older server version and is excluded from totals."
    );
}

#[test]
fn unknown_variants_drop_their_element_not_the_summary() {
    let known = vec![claude()];
    let decoded: UsageSummary = serde_json::from_value(raw(
        vec![
            bucket(),
            with(bucket(), json!({"provider": "future", "costUsd": 100.0})),
            with(bucket(), json!({"costSource": "future", "costUsd": 200.0})),
        ],
        vec![
            claude(),
            with(claude(), json!({"status": "future"})),
            source("future", "mac", "/f"),
        ],
    ))
    .unwrap();
    assert_eq!(decoded, summary(vec![bucket()], known));
    let merged = merge(&[("env-a", &decoded)]);
    assert_eq!((merged.cost_usd, merged.total_tokens), (10.0, 1160));
}

#[test]
fn machines_sharing_a_host_name_and_path_stay_apart() {
    let on = |volume: &str| {
        let mut source = claude();
        source["fingerprint"]["volumeId"] = json!(volume);
        summary(vec![bucket()], vec![source])
    };
    let merged = merge(&[("env-a", &on("1:1")), ("env-b", &on("2:9"))]);
    assert_eq!(merged.cost_usd, 20.0);
    assert!(merged.duplicate_sources.is_empty());

    // One directory seen from both sides of a Windows and WSL boundary.
    let side = |path: &str, volume: &str| {
        let mut source = source("claude", "MainPC", path);
        source["fingerprint"]["volumeId"] = json!(volume);
        source["fingerprint"]["physicalSourceId"] = json!("physical");
        summary(
            vec![with(bucket(), json!({"sourcePath": path}))],
            vec![source],
        )
    };
    let merged = merge(&[
        ("windows", &side("C:\\claude", "1:2")),
        ("wsl", &side("/mnt/c/claude", "3:4")),
    ]);
    assert_eq!((merged.cost_usd, merged.sessions), (10.0, 1));
}

#[test]
fn an_unpriced_model_has_no_cost_or_rate() {
    let unpriced = with(
        bucket(),
        json!({"model": "new", "costUsd": 0.0, "costSource": "unpriced", "unpricedRecords": 5}),
    );
    let merged = merge(&[("a", &summary(vec![bucket(), unpriced], vec![claude()]))]);
    let new = merged.models.iter().find(|m| m.model == "new").unwrap();
    assert!(new.cost_unknown());
    assert_eq!(new.cost_per_million(), None);
    // No `unpricedTokens` from an older server: estimated from the record share.
    assert_eq!(new.unpriced_tokens, 1160.0);
    assert_eq!(merged.unpriced_share, 0.5);
    let priced = &merged.models[0];
    assert_eq!(priced.cache_hit_rate(), Some(1000.0 / 1110.0));
    assert_eq!(merged.category_cost.unsplit, 10.0);
}

#[test]
fn figures_read_as_t3_writes_them() {
    let written: Vec<_> = [1_500.0, 1_250_000.0, 12_300.0, 999_999.0, 999.0, 0.0]
        .map(format::tokens)
        .into();
    assert_eq!(written, ["1.50K", "1.25M", "12.3K", "1M", "999", "0"]);
    assert_eq!(format::usd(1234.5), "$1,234.50");
    assert_eq!(format::usd(-0.001), "$0.00");
    assert_eq!(format::count(1_234_567), "1,234,567");
    assert_eq!(format::percent(0.0004), "<0.1%");
    assert_eq!(format::percent(0.9996), ">99.9%");
    assert_eq!(format::percent(0.125), "12.5%");
    assert_eq!(format::day_short("2026-08-07"), "Aug 7");
    assert_eq!(
        format::enumerate_days("2026-02-27", "2026-03-01"),
        ["2026-02-27", "2026-02-28", "2026-03-01"]
    );
    assert_eq!(
        format::hour_short("2026-08-07T15:17:00.000Z", "UTC"),
        "3 PM"
    );
    assert_eq!(
        format::hour_short("2026-10-25T01:00:00.000Z", "Europe/London"),
        "1 AM GMT"
    );
}

#[test]
fn skipped_records_are_totalled_into_one_warning() {
    let partial = |provider: &str, count: u64, message: &str| -> UsageSource {
        let mut source = source(provider, "demo", &format!("/demo/{provider}"));
        source["status"] = json!("partial");
        source["malformedRecords"] = json!(count);
        source["message"] = json!(message);
        serde_json::from_value(source).unwrap()
    };
    let sources = [
        partial("codex", 1, &format::malformed_warning(1)),
        partial(
            "claude",
            11,
            &format!(
                "Some files were unreadable. {}",
                format::malformed_warning(11)
            ),
        ),
    ];
    assert_eq!(
        format::source_messages(&sources),
        [
            "Some files were unreadable.".to_owned(),
            format::malformed_warning(12)
        ]
    );
}

#[test]
fn windows_are_whole_days_or_the_last_24_hours() {
    let now = DateTime::parse_from_rfc3339("2026-08-11T12:37:42.123Z")
        .unwrap()
        .to_utc();
    let day = window(Period::Day, now, "UTC");
    assert_eq!(day.since_time.as_deref(), Some("2026-08-10T12:37:00.000Z"));
    assert_eq!(day.until_time.as_deref(), Some("2026-08-11T12:37:00.000Z"));
    assert_eq!(
        format::enumerate_hour_starts(
            day.since_time.as_deref().unwrap(),
            day.until_time.as_deref().unwrap()
        )
        .len(),
        24
    );
    let week = window(Period::Week, now, "Pacific/Auckland");
    assert_eq!(
        (week.since_day.as_str(), week.until_day.as_str()),
        ("2026-08-06", "2026-08-12")
    );
    assert_eq!(week.since_time, None);
}

#[test]
fn a_real_servers_summary_decodes() {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/oracle/usage.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let fixture: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for name in ["summary", "summaryHourly"] {
        let captured = &fixture[name]["Ok"];
        let summary: UsageSummary = serde_json::from_value(captured.clone()).unwrap();
        assert_eq!(
            summary.buckets.len(),
            captured["buckets"].as_array().unwrap().len(),
            "{name}"
        );
        assert_eq!(
            summary.sources.len(),
            captured["sources"].as_array().unwrap().len(),
            "{name}"
        );
    }
}

#[test]
fn permissions_decide_and_legacy_scopes_stand_in() {
    let session = |value: Value| -> AuthSessionState {
        serde_json::from_value(with(
            json!({"authenticated": true, "auth": {"policy": "remote-reachable",
                   "bootstrapMethods": [], "sessionMethods": [],
                   "sessionCookieName": "c"}}),
            value,
        ))
        .unwrap()
    };
    let read = AuthScope::DiagnosticsRead;
    assert!(session_grants(
        &session(json!({"permissions": ["diagnostics:read"]})),
        read
    ));
    assert!(!session_grants(
        &session(json!({"scopes": ["orchestration:read"], "permissions": ["orchestration:read"]})),
        read
    ));
    assert!(session_grants(
        &session(json!({"scopes": ["orchestration:read"]})),
        read
    ));
}

/// A session that answers from a script and records what it was asked.
#[derive(Default)]
struct Scripted {
    access: Option<bool>,
    answers: Mutex<VecDeque<Option<Value>>>,
    calls: Mutex<Vec<(String, Value)>>,
    filter: Option<Value>,
    /// Holds automatic summary reads until notified.
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl Scripted {
    fn answering(answers: impl IntoIterator<Item = Option<Value>>) -> Self {
        Self {
            answers: Mutex::new(answers.into_iter().collect()),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.calls.lock().unwrap())
    }
}

#[async_trait]
impl UsageRpc for Scripted {
    async fn diagnostics_access(&self) -> Result<bool, CallFailed> {
        Ok(self.access.unwrap_or(true))
    }

    fn model_filter(&self) -> Option<Value> {
        self.filter.clone()
    }

    async fn call(&self, method: &str, payload: Value) -> Result<Value, CallFailed> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), payload.clone()));
        if let (Some(gate), false) = (&self.gate, payload["maxStaleMs"].is_null()) {
            gate.notified().await;
        }
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .flatten()
            .ok_or(CallFailed {
                not_connected: false,
            })
    }
}

async fn read(store: &UsageStore, rpc: &Scripted, mode: ReadMode) -> Vec<Reading> {
    let published = Arc::new(Mutex::new(Vec::new()));
    let sink = published.clone();
    let now = DateTime::parse_from_rfc3339("2026-08-07T12:00:00Z")
        .unwrap()
        .to_utc();
    store
        .read(
            "env",
            rpc,
            &window(Period::Week, now, "UTC"),
            mode,
            move |reading| sink.lock().unwrap().push(reading),
        )
        .await;
    Arc::into_inner(published).unwrap().into_inner().unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_first_read_is_provisional_then_settles_and_is_reused() {
    let refreshing = raw(
        vec![bucket()],
        vec![with(claude(), json!({"refreshing": true}))],
    );
    let settled = raw(vec![bucket()], vec![claude()]);
    let mut rpc = Scripted::answering([Some(refreshing), Some(settled.clone())]);
    rpc.filter = Some(json!({"exclude": [{"model": "x"}]}));
    let store = UsageStore::default();

    let states = read(&store, &rpc, ReadMode::Open).await;
    let shape: Vec<_> = states
        .iter()
        .map(|r| (r.summary.is_some(), r.pending, r.failure))
        .collect();
    assert_eq!(
        shape,
        [(false, true, None), (true, true, None), (true, false, None)]
    );
    let calls = rpc.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "server.getUsageSummary");
    assert_eq!(calls[0].1["provisional"], true);
    assert_eq!(calls[0].1["maxStaleMs"], 60_000);
    assert_eq!(calls[0].1["modelFilter"], rpc.filter.clone().unwrap());
    assert!(calls[0].1.get("ifRevision").is_none());
    assert_eq!(calls[1].1["awaitRefresh"], true);
    assert!(calls[1].1.get("provisional").is_none());

    // Within two minutes the answer is reused.
    let states = read(&store, &rpc, ReadMode::Open).await;
    assert_eq!(states.len(), 1);
    assert!(rpc.calls().is_empty());

    // Later it is read again, the old figures staying meanwhile.
    tokio::time::advance(std::time::Duration::from_secs(121)).await;
    rpc.answers.lock().unwrap().push_back(Some(settled));
    let states = read(&store, &rpc, ReadMode::Open).await;
    assert!(states[0].pending && states[0].summary.is_some());
    assert!(rpc.calls()[0].1.get("provisional").is_none());
}

#[tokio::test]
async fn refresh_fetches_prices_first_and_reads_even_if_that_fails() {
    let settled = raw(vec![bucket()], vec![claude()]);
    let rpc = Scripted::answering([None, Some(settled)]);
    let states = read(&UsageStore::default(), &rpc, ReadMode::Refresh).await;
    let calls = rpc.calls();
    let methods: Vec<_> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(
        methods,
        ["server.refreshUsageRates", "server.getUsageSummary"]
    );
    assert_eq!(calls[0].1, json!({}));
    assert!(calls[1].1.get("maxStaleMs").is_none());
    assert!(calls[1].1.get("provisional").is_none());
    assert_eq!(states.last().unwrap().failure, None);
}

#[tokio::test]
async fn a_failed_follow_up_keeps_the_provisional_figures() {
    let refreshing = raw(
        vec![bucket()],
        vec![with(claude(), json!({"refreshing": true}))],
    );
    let rpc = Scripted::answering([Some(refreshing), None]);
    let states = read(&UsageStore::default(), &rpc, ReadMode::Open).await;
    let last = states.last().unwrap();
    assert_eq!(last.failure, Some(UsageFailure::Failed));
    assert!(last.summary.is_some());
}

#[tokio::test]
async fn refresh_is_not_swallowed_by_a_read_already_under_way() {
    let settled = raw(vec![bucket()], vec![claude()]);
    let gate = Arc::new(tokio::sync::Notify::new());
    let rpc = Scripted {
        gate: Some(gate.clone()),
        ..Scripted::answering([Some(json!({})), Some(settled.clone()), Some(settled)])
    };
    let store = UsageStore::default();
    let open = read(&store, &rpc, ReadMode::Open);
    let refresh = async {
        tokio::task::yield_now().await;
        let states = read(&store, &rpc, ReadMode::Refresh).await;
        gate.notify_one();
        states
    };
    let (_, states) = tokio::join!(open, refresh);
    assert_eq!(states.last().unwrap().failure, None);
    assert!(states.last().unwrap().summary.is_some());
}

#[tokio::test]
async fn failures_and_missing_access_are_states() {
    let store = UsageStore::default();
    let rpc = Scripted::answering([None]);
    let states = read(&store, &rpc, ReadMode::Open).await;
    assert_eq!(states.last().unwrap().failure, Some(UsageFailure::Failed));

    // A failed read is asked again, not remembered.
    let rpc = Scripted::answering([None]);
    read(&store, &rpc, ReadMode::Open).await;
    assert_eq!(rpc.calls().len(), 1);

    let rpc = Scripted {
        access: Some(false),
        ..Scripted::default()
    };
    let states = read(&store, &rpc, ReadMode::Open).await;
    assert_eq!(states.last().unwrap().failure, Some(UsageFailure::NoAccess));
    assert!(rpc.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn opening_limits_rereads_at_most_every_five_minutes() {
    let store = UsageStore::default();
    let rpc = Scripted::default();
    store.refresh_limits("env", &rpc, true).await;
    store.refresh_limits("env", &rpc, true).await;
    store.refresh_limits("env", &rpc, false).await;
    let fresh: Vec<_> = rpc
        .calls()
        .into_iter()
        .map(|(method, payload)| {
            assert_eq!(method, "server.refreshProviders");
            assert_eq!(payload["limitsOnly"], true);
            payload["fresh"].as_bool().unwrap()
        })
        .collect();
    assert_eq!(fresh, [false, true]);
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    store.refresh_limits("env", &rpc, true).await;
    assert_eq!(rpc.calls().len(), 1);
}

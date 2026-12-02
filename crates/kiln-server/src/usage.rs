//! `server.getUsageSummary` and `server.refreshUsageRates`: what the agents' own transcripts say
//! about token use, by day (or hour), provider and model (T3's `UsageService`; the wire shape is
//! `fixtures/ws/oracle/usage.json`, captured from a real server).
//!
//! Claude (`~/.claude/projects`) and Codex (`~/.codex/sessions`) transcripts are read; the other
//! providers T3 knows are listed as missing. Costs come from a small built-in price table
//! (T3 reads LiteLLM's): a model it does not list is `unpriced`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, SecondsFormat, TimeZone as _, Timelike as _, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rpc::{Registry, RpcError};
use kiln_protocol::auth::AuthScope;

const CONTRACT_VERSION: u32 = 6;

/// Where each provider keeps the transcripts that are read.
#[derive(Clone, Debug)]
pub struct Roots {
    pub claude: PathBuf,
    pub codex: PathBuf,
}

impl Roots {
    pub fn of_home(home: &Path) -> Self {
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"))
            .join("projects");
        Self {
            claude,
            codex: home.join(".codex/sessions"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryInput {
    pub since_day: String,
    pub until_day: String,
    pub time_zone: String,
    pub resolution: Option<String>,
    pub since_time: Option<String>,
    pub until_time: Option<String>,
}

/// `UsageReadError`.
#[derive(Debug, PartialEq)]
pub struct UsageError {
    pub reason: &'static str,
    pub detail: String,
}

impl UsageError {
    fn invalid(detail: impl Into<String>) -> Self {
        Self {
            reason: "invalidWindow",
            detail: detail.into(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"_tag": "UsageReadError", "reason": self.reason, "detail": self.detail})
    }
}

/// Dollars per million tokens: input, cache read, cache write, output.
struct Rates([f64; 4]);

/// The built-in price table, by model-name prefix. Longest prefix wins.
const PRICES: &[(&str, Rates)] = &[
    ("claude-opus-5", Rates([4.0, 0.4, 8.0, 20.0])),
    ("claude-sonnet-5", Rates([2.0, 0.2, 3.7, 10.0])),
    ("claude-haiku-5", Rates([1.0, 0.1, 1.25, 5.0])),
];

fn rates_of(model: &str) -> Option<&'static Rates> {
    PRICES
        .iter()
        .filter(|(prefix, _)| model.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, rates)| rates)
}

/// One request's usage.
struct Record {
    at: DateTime<Utc>,
    model: String,
    uncached: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    session: String,
}

#[derive(Default)]
struct Bucket {
    totals: [u64; 5],
    records: u64,
    unpriced_records: u64,
    unpriced_tokens: u64,
    cost: [f64; 4],
    savings: f64,
    sessions: HashSet<String>,
}

fn files_under(root: &Path, since: SystemTimeFloor) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == "jsonl") => {
                    let fresh = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .map(|m| m >= since.0)
                        .unwrap_or(true);
                    if fresh {
                        found.push(path);
                    }
                }
                _ => {}
            }
        }
    }
    found.sort();
    found
}

struct SystemTimeFloor(std::time::SystemTime);

fn read_time(value: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

/// Claude transcript lines: assistant messages carry `message.usage`; the same message repeats
/// across lines (one per content block), so the first sighting of `message.id` counts.
fn claude_records(
    text: &str,
    session: &str,
    seen: &mut HashSet<String>,
    bad: &mut u64,
) -> Vec<Record> {
    let mut records = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            *bad += 1;
            continue;
        };
        let message = &entry["message"];
        if entry["type"] != "assistant" || !message["usage"].is_object() {
            continue;
        }
        let model = message["model"].as_str().unwrap_or_default();
        if model.is_empty() || model.starts_with('<') {
            continue;
        }
        if let Some(id) = message["id"].as_str()
            && !seen.insert(format!(
                "{id}:{}",
                entry["requestId"].as_str().unwrap_or_default()
            ))
        {
            continue;
        }
        let Some(at) = read_time(&entry["timestamp"]) else {
            continue;
        };
        let usage = &message["usage"];
        records.push(Record {
            at,
            model: model.to_owned(),
            uncached: count(&usage["input_tokens"]),
            cached: count(&usage["cache_read_input_tokens"]),
            cache_write: count(&usage["cache_creation_input_tokens"]),
            output: count(&usage["output_tokens"]),
            reasoning: 0,
            session: session.to_owned(),
        });
    }
    records
}

/// Codex rollouts: `turn_context` names the model; `token_count` events report each request's
/// `last_token_usage` (input includes the cached part; reasoning is part of output).
fn codex_records(text: &str, session: &str, bad: &mut u64) -> Vec<Record> {
    let mut records = Vec::new();
    let mut model = String::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            *bad += 1;
            continue;
        };
        let payload = &entry["payload"];
        match entry["type"].as_str() {
            Some("turn_context") => {
                if let Some(name) = payload["model"].as_str() {
                    model = name.to_owned();
                }
            }
            Some("event_msg") if payload["type"] == "token_count" => {
                let last = &payload["info"]["last_token_usage"];
                let (Some(at), true) = (read_time(&entry["timestamp"]), last.is_object()) else {
                    continue;
                };
                let (input, cached) = (
                    count(&last["input_tokens"]),
                    count(&last["cached_input_tokens"]),
                );
                records.push(Record {
                    at,
                    model: if model.is_empty() {
                        "unknown".into()
                    } else {
                        model.clone()
                    },
                    uncached: input.saturating_sub(cached),
                    cached,
                    cache_write: 0,
                    output: count(&last["output_tokens"]),
                    reasoning: count(&last["reasoning_output_tokens"]),
                    session: session.to_owned(),
                });
            }
            _ => {}
        }
    }
    records
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

struct Scan {
    files: u64,
    malformed: u64,
    sessions: HashSet<String>,
    exists: bool,
}

/// Reads the summary for `input` from the transcripts under `roots`.
pub fn summarize(roots: &Roots, input: &SummaryInput) -> Result<Value, UsageError> {
    let started = std::time::Instant::now();
    let day = |text: &str, name: &str| {
        NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .map_err(|_| UsageError::invalid(format!("{name} '{text}' is not a YYYY-MM-DD day")))
    };
    let (since_day, until_day) = (
        day(&input.since_day, "sinceDay")?,
        day(&input.until_day, "untilDay")?,
    );
    if since_day > until_day {
        return Err(UsageError::invalid(format!(
            "sinceDay '{}' is after untilDay '{}'",
            input.since_day, input.until_day
        )));
    }
    let zone: Tz = input
        .time_zone
        .parse()
        .map_err(|_| UsageError::invalid(format!("Unknown time zone '{}'", input.time_zone)))?;
    let hourly = input.resolution.as_deref() == Some("hour");
    let instant = |text: &Option<String>| text.as_deref().and_then(|t| read_time(&json!(t)));
    let window = if hourly {
        match (instant(&input.since_time), instant(&input.until_time)) {
            (Some(since), Some(until)) if since <= until => Some((since, until)),
            _ => {
                return Err(UsageError::invalid(
                    "Hourly usage requires valid sinceTime and untilTime instants",
                ));
            }
        }
    } else {
        None
    };
    let in_window = |at: DateTime<Utc>| match window {
        Some((since, until)) => at >= since && at < until,
        None => {
            let local = at.with_timezone(&zone).date_naive();
            local >= since_day && local <= until_day
        }
    };
    // Files untouched since a day before the window cannot hold its records.
    let floor = since_day
        .and_hms_opt(0, 0, 0)
        .and_then(|t| zone.from_local_datetime(&t).earliest())
        .map(|t| t.with_timezone(&Utc) - chrono::Duration::days(1))
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    let floor = SystemTimeFloor(std::time::SystemTime::from(floor));

    let mut buckets: BTreeMap<(String, Option<String>, &'static str, String), Bucket> =
        BTreeMap::new();
    let mut sources = Vec::new();
    let mut seen_claude = HashSet::new();
    for (provider, root) in [("claude", &roots.claude), ("codex", &roots.codex)] {
        let mut scan = Scan {
            files: 0,
            malformed: 0,
            sessions: HashSet::new(),
            exists: root.is_dir(),
        };
        for path in files_under(root, SystemTimeFloor(floor.0)) {
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            scan.files += 1;
            let session = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let records = if provider == "claude" {
                claude_records(&text, &session, &mut seen_claude, &mut scan.malformed)
            } else {
                codex_records(&text, &session, &mut scan.malformed)
            };
            for record in records.into_iter().filter(|r| in_window(r.at)) {
                scan.sessions.insert(record.session.clone());
                let local = record.at.with_timezone(&zone);
                let hour_start = hourly.then(|| {
                    record
                        .at
                        .with_minute(0)
                        .and_then(|t| t.with_second(0))
                        .and_then(|t| t.with_nanosecond(0))
                        .unwrap_or(record.at)
                        .to_rfc3339_opts(SecondsFormat::Millis, true)
                });
                let key = (
                    local.format("%Y-%m-%d").to_string(),
                    hour_start,
                    provider,
                    record.model.clone(),
                );
                let bucket = buckets.entry(key).or_default();
                let tokens = [
                    record.uncached,
                    record.cached,
                    record.cache_write,
                    record.output,
                    record.reasoning,
                ];
                for (total, add) in bucket.totals.iter_mut().zip(tokens) {
                    *total += add;
                }
                bucket.records += 1;
                bucket.sessions.insert(record.session.clone());
                match rates_of(&record.model) {
                    Some(Rates([input_rate, read_rate, write_rate, output_rate])) => {
                        let per = |tokens: u64, rate: f64| tokens as f64 * rate / 1e6;
                        bucket.cost[0] += per(record.uncached, *input_rate);
                        bucket.cost[1] += per(record.cached, *read_rate);
                        bucket.cost[2] += per(record.cache_write, *write_rate);
                        bucket.cost[3] += per(record.output, *output_rate);
                        bucket.savings += per(record.cached, input_rate - read_rate);
                    }
                    None => {
                        bucket.unpriced_records += 1;
                        bucket.unpriced_tokens +=
                            record.uncached + record.cached + record.cache_write + record.output;
                    }
                }
            }
        }
        scan.sessions.shrink_to_fit();
        sources.push((provider, root, scan));
    }

    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".into());
    let source_json = |provider: &str, root: &Path, scan: &Scan| {
        json!({
            "fingerprint": {"hostId": host, "provider": provider,
                            "resolvedHomePath": root.display().to_string(), "volumeId": ""},
            "status": if scan.exists { "ok" } else { "missing" },
            "scannedFiles": scan.files, "skippedFiles": 0, "malformedRecords": scan.malformed,
            "distinctSessions": scan.sessions.len(),
            "message": if scan.exists { Value::Null } else { json!("No transcript directory on this environment.") },
        })
    };
    let mut source_values: Vec<Value> = sources
        .iter()
        .map(|(provider, root, scan)| source_json(provider, root, scan))
        .collect();
    // The providers T3 reads that this server does not: listed, as T3 lists absent ones.
    for provider in ["grok", "pi", "opencode", "antigravity"] {
        let scan = Scan {
            files: 0,
            malformed: 0,
            sessions: HashSet::new(),
            exists: false,
        };
        source_values.push(source_json(provider, Path::new(""), &scan));
    }

    let bucket_values: Vec<Value> = buckets
        .into_iter()
        .map(|((day, hour, provider, model), b)| {
            let priced = b.records > b.unpriced_records;
            let root = if provider == "claude" {
                &roots.claude
            } else {
                &roots.codex
            };
            let mut value = json!({
                "day": day, "provider": provider, "model": model,
                "sourcePath": root.display().to_string(),
                "totals": {"uncachedInputTokens": b.totals[0], "cachedInputTokens": b.totals[1],
                           "cacheCreationTokens": b.totals[2], "outputTokens": b.totals[3],
                           "reasoningTokens": b.totals[4]},
                "costUsd": round6(b.cost.iter().sum()),
                "cacheSavingsUsd": round6(b.savings),
                "costSource": if priced { "modelPriced" } else { "unpriced" },
                "records": b.records, "unpricedRecords": b.unpriced_records,
                "unpricedTokens": b.unpriced_tokens, "sessions": b.sessions.len(),
            });
            if priced {
                value["categoryCostUsd"] = json!({
                    "input": round6(b.cost[0]), "cacheRead": round6(b.cost[1]),
                    "cacheWrite": round6(b.cost[2]), "output": round6(b.cost[3])});
            }
            if let Some(hour) = hour {
                value["hourStart"] = json!(hour);
            }
            value
        })
        .collect();

    Ok(json!({
        "contractVersion": CONTRACT_VERSION,
        "readAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "timeZone": input.time_zone, "sinceDay": input.since_day, "untilDay": input.until_day,
        "buckets": bucket_values, "sources": source_values, "pricing": pricing(),
        "scanDurationMs": started.elapsed().as_millis() as u64,
    }))
}

/// `UsagePricing`: the built-in table.
pub fn pricing() -> Value {
    json!({"status": "cached", "source": "built-in price table", "fetchedAt": Value::Null,
           "knownModels": PRICES.len()})
}

pub(crate) fn register(registry: &mut Registry, home: PathBuf) {
    registry.register_unary(
        "server.getUsageSummary",
        AuthScope::OrchestrationRead,
        move |_, input: SummaryInput| {
            let roots = Roots::of_home(&home);
            async move {
                tokio::task::spawn_blocking(move || summarize(&roots, &input))
                    .await
                    .map_err(|e| {
                        RpcError::Fail(json!({"_tag": "UsageReadError",
                        "reason": "scanFailed", "detail": e.to_string()}))
                    })?
                    .map_err(|e| RpcError::Fail(e.to_json()))
            }
        },
    );
    registry.register_unary(
        "server.refreshUsageRates",
        AuthScope::OrchestrationRead,
        |_, _: Value| async { Ok(pricing()) },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, lines: &[Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(path, text.join("\n")).unwrap();
    }

    fn assistant(
        id: &str,
        at: &str,
        model: &str,
        input: u64,
        read: u64,
        write: u64,
        out: u64,
    ) -> Value {
        json!({"type": "assistant", "timestamp": at, "requestId": format!("req-{id}"),
               "message": {"id": id, "model": model, "usage": {
                   "input_tokens": input, "cache_read_input_tokens": read,
                   "cache_creation_input_tokens": write, "output_tokens": out}}})
    }

    fn input(since: &str, until: &str, zone: &str) -> SummaryInput {
        SummaryInput {
            since_day: since.into(),
            until_day: until.into(),
            time_zone: zone.into(),
            resolution: None,
            since_time: None,
            until_time: None,
        }
    }

    fn fixture() -> (tempfile::TempDir, Roots) {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            claude: dir.path().join("claude"),
            codex: dir.path().join("codex"),
        };
        write(
            &roots.claude.join("proj/s1.jsonl"),
            &[
                assistant(
                    "m1",
                    "2026-12-01T23:30:00Z",
                    "claude-opus-5-5",
                    10,
                    1_000_000,
                    100_000,
                    1_000,
                ),
                // The same message again (one line per content block) counts once.
                assistant(
                    "m1",
                    "2026-12-01T23:30:00Z",
                    "claude-opus-5-5",
                    10,
                    1_000_000,
                    100_000,
                    1_000,
                ),
                assistant(
                    "m2",
                    "2026-12-02T10:00:00Z",
                    "claude-opus-5-5",
                    5,
                    0,
                    0,
                    500,
                ),
                assistant("m3", "2026-12-02T11:00:00Z", "claude-mystery-1", 7, 0, 0, 3),
                json!({"type": "user", "timestamp": "2026-12-02T11:00:00Z"}),
                assistant(
                    "m4",
                    "2026-11-20T10:00:00Z",
                    "claude-opus-5-5",
                    99,
                    0,
                    0,
                    99,
                ),
            ],
        );
        write(
            &roots.codex.join("2026/12/02/rollout-a.jsonl"),
            &[
                json!({"type": "turn_context", "payload": {"model": "gpt-6-luna"}}),
                json!({"type": "event_msg", "timestamp": "2026-12-02T09:00:00Z",
                       "payload": {"type": "token_count", "info": {"last_token_usage": {
                           "input_tokens": 1000, "cached_input_tokens": 400,
                           "output_tokens": 50, "reasoning_output_tokens": 20}}}}),
            ],
        );
        (dir, roots)
    }

    #[test]
    fn transcripts_become_day_buckets_priced_by_model() {
        let (_dir, roots) = fixture();
        let summary = summarize(&roots, &input("2026-12-01", "2026-12-02", "UTC")).unwrap();
        assert_eq!(summary["contractVersion"], 6);
        let buckets = summary["buckets"].as_array().unwrap();
        let find = |day: &str, model: &str| {
            buckets
                .iter()
                .find(|b| b["day"] == day && b["model"] == model)
                .unwrap_or_else(|| panic!("{day} {model}: {buckets:?}"))
        };
        // The duplicate line and the day outside the window are not counted.
        let first = find("2026-12-01", "claude-opus-5-5");
        assert_eq!(first["records"], 1);
        assert_eq!(first["totals"]["cachedInputTokens"], 1_000_000);
        assert_eq!(first["costSource"], "modelPriced");
        // 10×$4 + 1M×$0.4 + 100k×$8 + 1k×$20 per million.
        assert_eq!(first["costUsd"], 0.00004 + 0.4 + 0.8 + 0.02);
        assert_eq!(first["cacheSavingsUsd"], 3.6);
        let unknown = find("2026-12-02", "claude-mystery-1");
        assert_eq!(unknown["costSource"], "unpriced");
        assert_eq!(unknown["unpricedTokens"], 10);
        assert!(unknown.get("categoryCostUsd").is_none());
        // Codex: cached input is part of `input_tokens`; reasoning is part of output.
        let codex = find("2026-12-02", "gpt-6-luna");
        assert_eq!(codex["provider"], "codex");
        assert_eq!(codex["totals"]["uncachedInputTokens"], 600);
        assert_eq!(codex["totals"]["cachedInputTokens"], 400);
        assert_eq!(codex["totals"]["reasoningTokens"], 20);
        let claude_source = &summary["sources"][0];
        assert_eq!(claude_source["status"], "ok");
        assert_eq!(claude_source["scannedFiles"], 1);
        assert_eq!(claude_source["distinctSessions"], 1);
        assert_eq!(summary["sources"][2]["status"], "missing");
    }

    #[test]
    fn days_follow_the_requested_time_zone() {
        let (_dir, roots) = fixture();
        // 23:30 UTC on the 1st is already the 2nd at +01:00.
        let summary =
            summarize(&roots, &input("2026-12-02", "2026-12-02", "Europe/London")).unwrap();
        let days: Vec<_> = summary["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["day"].as_str().unwrap().to_owned())
            .collect();
        assert!(days.iter().all(|d| d == "2026-12-02"), "{days:?}");
        let tokyo = summarize(&roots, &input("2026-12-02", "2026-12-02", "Asia/Tokyo")).unwrap();
        // 23:30 UTC on the 1st is 08:30 on the 2nd in Tokyo.
        assert!(
            tokyo["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["totals"]["cachedInputTokens"] == 1_000_000)
        );
    }

    #[test]
    fn hourly_summaries_need_instants_and_carry_the_hour() {
        let (_dir, roots) = fixture();
        let mut hourly = input("2026-12-02", "2026-12-02", "UTC");
        hourly.resolution = Some("hour".into());
        assert_eq!(
            summarize(&roots, &hourly).unwrap_err(),
            UsageError::invalid("Hourly usage requires valid sinceTime and untilTime instants")
        );
        hourly.since_time = Some("2026-12-02T09:00:00Z".into());
        hourly.until_time = Some("2026-12-02T10:30:00Z".into());
        let summary = summarize(&roots, &hourly).unwrap();
        let mut hours: Vec<_> = summary["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["hourStart"].as_str().unwrap().to_owned())
            .collect();
        hours.sort();
        assert_eq!(
            hours,
            ["2026-12-02T09:00:00.000Z", "2026-12-02T10:00:00.000Z"]
        );
    }

    #[test]
    fn bad_windows_are_refused_with_t3s_wording() {
        let (_dir, roots) = fixture();
        assert_eq!(
            summarize(&roots, &input("2026-12-03", "2026-12-02", "UTC")).unwrap_err(),
            UsageError::invalid("sinceDay '2026-12-03' is after untilDay '2026-12-02'")
        );
        assert_eq!(
            summarize(&roots, &input("2026-12-01", "2026-12-02", "Mars/Base"))
                .unwrap_err()
                .reason,
            "invalidWindow"
        );
        let err = summarize(&roots, &input("2026-12-03", "2026-12-02", "UTC")).unwrap_err();
        assert_eq!(err.to_json()["_tag"], "UsageReadError");
    }

    #[test]
    fn a_missing_transcript_directory_is_reported_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let roots = Roots {
            claude: dir.path().join("a"),
            codex: dir.path().join("b"),
        };
        let summary = summarize(&roots, &input("2026-12-01", "2026-12-02", "UTC")).unwrap();
        assert_eq!(summary["buckets"], json!([]));
        assert_eq!(summary["sources"][0]["status"], "missing");
        assert_eq!(
            summary["sources"][0]["message"],
            "No transcript directory on this environment."
        );
    }
}

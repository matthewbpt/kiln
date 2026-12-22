//! Codex usage de-duplication (ticket USE2, GitHub issue #16). Every expectation is an assertion of T3's own
//! `codexUsage.test.ts` (parseCodexLine), replayed as one Codex rollout through
//! `server.getUsageSummary`; the cases are named after T3's. The ignored ones are USE2: remove the
//! `ignore` as each passes. `guard_*` pass today and catch a fix that drops real requests.
//! Not covered here: de-duplication across files must keep T3's response-id keys (7 of 9 eval
//! attempts overwrote them).

mod support;

use std::path::Path;
use std::sync::Arc;

use kiln_server::usage::PriceSource;
use serde_json::{Value, json};
use support::{Harness, fake_provider::FakeProvider};

#[derive(Debug)]
struct NoPrices;

#[async_trait::async_trait]
impl PriceSource for NoPrices {
    async fn fetch(&self) -> Option<Value> {
        None
    }
}

const AT: &str = "2026-08-01T05:17:49.919Z";

fn meta(id: &str, at: &str, extra: Value) -> Value {
    let mut payload = json!({"type": "session_meta", "id": id});
    for (k, v) in extra.as_object().unwrap() {
        payload[k] = v.clone();
    }
    json!({"type": "session_meta", "timestamp": at, "payload": payload})
}

fn turn(at: &str) -> Value {
    json!({"type": "turn_context", "timestamp": at,
           "payload": {"type": "turn_context", "model": "gpt-5.6-sol"}})
}

fn legacy(at: &str, input: u64, cached: u64, output: u64) -> Value {
    json!({"type": "event_msg", "timestamp": at, "payload": {"type": "token_count", "info": {
        "last_token_usage": {"input_tokens": input, "cached_input_tokens": cached,
            "cache_write_input_tokens": 0, "output_tokens": output, "reasoning_output_tokens": 0}}}})
}

fn c(input: u64, output: u64) -> Value {
    json!({"input_tokens": input, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
           "output_tokens": output, "reasoning_output_tokens": 0, "total_tokens": input + output})
}

fn counted(at: &str, last: Value, total: Option<Value>, extra: Value) -> Value {
    let mut info = json!({"last_token_usage": last});
    if let Some(total) = total {
        info["total_token_usage"] = total;
    }
    for (k, v) in extra.as_object().unwrap() {
        info[k] = v.clone();
    }
    json!({"type": "event_msg", "timestamp": at, "payload": {"type": "token_count", "info": info}})
}

fn cc(last: Value, total: Value) -> Value {
    counted(AT, last, Some(total), json!({}))
}

/// Codex (uncached input, output) summed over every bucket of the day.
async fn billed(lines: &[Value]) -> (u64, u64) {
    let home = tempfile::tempdir().unwrap();
    let harness = Harness::start_fake_in_with(home, &FakeProvider::new(), |options| {
        options.usage_prices = Arc::new(NoPrices);
    })
    .await;
    let path = harness
        .home
        .path()
        .join("agents/.codex/sessions/2026/08/01/rollout-probe.jsonl");
    write(&path, lines);
    let mut rpc = harness.rpc().await;
    let summary = rpc
        .ok(
            "server.getUsageSummary",
            json!({"sinceDay": "2026-07-31", "untilDay": "2026-08-02", "timeZone": "UTC"}),
        )
        .await;
    let mut sums = (0, 0);
    for bucket in summary["buckets"].as_array().unwrap() {
        if bucket["provider"] == "codex" {
            sums.0 += bucket["totals"]["uncachedInputTokens"].as_u64().unwrap();
            sums.1 += bucket["totals"]["outputTokens"].as_u64().unwrap();
        }
    }
    sums
}

fn write(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(path, text).unwrap();
}

fn head() -> Vec<Value> {
    vec![
        meta(
            "019fbbc1-b12c-7360-a685-28c181f0025f",
            "2026-08-01T05:17:41.289Z",
            json!({}),
        ),
        turn("2026-08-01T05:17:42.694Z"),
    ]
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn skips_a_repeated_token_count() {
    let mut lines = head();
    lines.extend([legacy(AT, 100, 0, 10), legacy(AT, 100, 0, 10)]);
    assert_eq!(billed(&lines).await, (100, 10));
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn does_not_consume_counters_before_the_model_is_known() {
    let lines = vec![
        legacy(AT, 100, 0, 10),
        turn("2026-08-01T05:17:42.694Z"),
        legacy(AT, 100, 0, 10),
    ];
    assert_eq!(billed(&lines).await, (100, 10));
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn ignores_stale_snapshots_and_context_estimates() {
    let request = c(100, 20);
    let mut lines = head();
    lines.extend([
        cc(request.clone(), request.clone()),
        cc(c(20, 5), request.clone()),
        counted(
            AT,
            json!({"input_tokens": 0, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
                   "output_tokens": 0, "reasoning_output_tokens": 0, "total_tokens": 20330}),
            Some(request.clone()),
            json!({"model_context_window": 258400}),
        ),
        cc(request, c(200, 40)),
    ]);
    assert_eq!(billed(&lines).await, (200, 40));
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn does_not_rebill_legacy_requests_or_drop_the_next_delta() {
    let first = c(100, 20);
    let mut lines = head();
    lines.extend([
        cc(first.clone(), first.clone()),
        counted(AT, first, None, json!({})),
        counted(AT, c(20, 5), None, json!({})),
        cc(c(20, 5), c(120, 25)),
        cc(c(10, 2), c(130, 27)),
    ]);
    assert_eq!(billed(&lines).await, (130, 27));
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn ignores_a_replay_of_the_sequences_first_request() {
    let request = c(100, 20);
    let mut lines = head();
    lines.extend([
        cc(request.clone(), request.clone()),
        cc(request.clone(), c(200, 40)),
        cc(request.clone(), request.clone()),
        cc(request, c(300, 60)),
    ]);
    assert_eq!(billed(&lines).await, (300, 60));
}

fn stamped(at: &str, mut line: Value) -> Value {
    line["timestamp"] = json!(at);
    line
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn drops_a_forks_copied_burst_and_keeps_its_real_requests() {
    let fork = "2026-08-01T05:00:00.000Z";
    let lines = vec![
        meta("child", fork, json!({"forked_from_id": "parent"})),
        meta("parent", fork, json!({})),
        turn(fork),
        stamped("2026-08-01T05:00:00.001Z", cc(c(100, 10), c(100, 10))),
        stamped("2026-08-01T05:00:00.002Z", cc(c(200, 20), c(300, 30))),
        stamped("2026-08-01T05:00:06.000Z", cc(c(200, 20), c(500, 50))),
        stamped("2026-08-01T05:00:06.100Z", cc(c(400, 40), c(900, 90))),
    ];
    assert_eq!(billed(&lines).await, (600, 60));
}

#[tokio::test]
#[ignore = "USE2: not de-duplicated yet"]
async fn recognises_subagent_spawns_as_forks() {
    let spawn = "2026-08-01T05:00:00.000Z";
    let lines = vec![
        meta(
            "child",
            spawn,
            json!({"source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent"}}}}),
        ),
        turn(spawn),
        legacy("2026-08-01T05:00:00.001Z", 100, 0, 10),
    ];
    assert_eq!(billed(&lines).await, (0, 0));
}

#[tokio::test]
async fn guard_a_rollout_that_is_not_a_fork_is_billed() {
    let lines = vec![
        meta("root", "2026-08-01T05:00:00.000Z", json!({})),
        turn("2026-08-01T05:00:00.100Z"),
        legacy("2026-08-01T05:00:00.200Z", 100, 0, 10),
    ];
    assert_eq!(billed(&lines).await, (100, 10));
}

#[tokio::test]
async fn guard_bills_the_first_request_after_a_resume_restarts_the_counters() {
    let mut lines = head();
    lines.extend([
        cc(c(100, 20), c(100, 20)),
        cc(c(30, 5), c(30, 5)),
        cc(c(10, 2), c(40, 7)),
    ]);
    assert_eq!(billed(&lines).await, (140, 27));
}

#[tokio::test]
async fn guard_bills_a_genuine_restart_at_a_new_time() {
    let request = c(100, 20);
    let mut lines = head();
    lines.extend([
        cc(request.clone(), request.clone()),
        cc(request.clone(), c(200, 40)),
        stamped("2026-08-01T05:18:49.919Z", cc(request.clone(), request)),
        cc(c(30, 5), c(130, 25)),
    ]);
    assert_eq!(billed(&lines).await, (330, 65));
}

#[tokio::test]
async fn guard_a_context_window_estimate_does_not_lose_the_next_request() {
    let mut lines = head();
    let estimate = json!({"input_tokens": 0, "cached_input_tokens": 0, "cache_write_input_tokens": 0,
        "output_tokens": 0, "reasoning_output_tokens": 0, "total_tokens": 1000});
    let mut estimate_last = estimate.clone();
    estimate_last["total_tokens"] = json!(880);
    let mut next_total = c(10, 2);
    next_total["total_tokens"] = json!(1012);
    lines.extend([
        cc(c(100, 20), c(100, 20)),
        counted(
            AT,
            estimate_last,
            Some(estimate),
            json!({"model_context_window": 1000}),
        ),
        cc(c(10, 2), next_total),
    ]);
    assert_eq!(billed(&lines).await, (110, 22));
}

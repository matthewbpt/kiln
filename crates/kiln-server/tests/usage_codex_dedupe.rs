//! T3's codexUsage.test.ts cases replayed through server.getUsageSummary.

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

async fn buckets(rollouts: &[&[Value]]) -> Vec<Value> {
    let home = tempfile::tempdir().unwrap();
    let harness = Harness::start_fake_in_with(home, &FakeProvider::new(), |options| {
        options.usage_prices = Arc::new(NoPrices);
    })
    .await;
    let sessions = harness
        .home
        .path()
        .join("agents/.codex/sessions/2026/08/01");
    for (index, lines) in rollouts.iter().enumerate() {
        write(
            &sessions.join(format!("rollout-probe-{index}.jsonl")),
            lines,
        );
    }
    let mut rpc = harness.rpc().await;
    let summary = rpc
        .ok(
            "server.getUsageSummary",
            json!({"sinceDay": "2026-07-31", "untilDay": "2026-08-02", "timeZone": "UTC"}),
        )
        .await;
    summary["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|bucket| bucket["provider"] == "codex")
        .cloned()
        .collect()
}

fn tokens(bucket: &Value) -> (u64, u64) {
    (
        bucket["totals"]["uncachedInputTokens"].as_u64().unwrap(),
        bucket["totals"]["outputTokens"].as_u64().unwrap(),
    )
}

async fn billed(lines: &[Value]) -> (u64, u64) {
    buckets(&[lines])
        .await
        .iter()
        .map(tokens)
        .fold((0, 0), |(input, output), (i, o)| (input + i, output + o))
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
async fn skips_a_repeated_token_count() {
    let mut lines = head();
    lines.extend([legacy(AT, 100, 0, 10), legacy(AT, 100, 0, 10)]);
    assert_eq!(billed(&lines).await, (100, 10));
}

#[tokio::test]
async fn does_not_consume_counters_before_the_model_is_known() {
    let lines = vec![
        legacy(AT, 100, 0, 10),
        turn("2026-08-01T05:17:42.694Z"),
        legacy(AT, 100, 0, 10),
    ];
    assert_eq!(billed(&lines).await, (100, 10));
}

#[tokio::test]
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

fn request(at: &str, id: &str, usage: Value) -> Value {
    json!({"type": "token_usage_record", "timestamp": at, "payload": {
        "response_id": id, "usage": usage
    }})
}

#[tokio::test]
async fn ledger_bills_compaction_and_interruption_across_resumed_snapshots() {
    let mut lines = head();
    let mut estimate = c(0, 0);
    estimate["total_tokens"] = json!(40);
    lines.extend([
        cc(c(100, 20), c(1000, 200)),
        request(AT, "first", c(80, 10)),
        cc(c(80, 10), c(580, 110)),
        cc(c(80, 10), c(580, 110)),
        request(AT, "compaction", c(90, 15)),
        turn(AT),
        cc(estimate, c(580, 110)),
        request(AT, "second", c(30, 5)),
        cc(c(30, 5), c(610, 115)),
        turn(AT),
        cc(c(20, 2), c(630, 117)),
        request(AT, "interrupted", c(40, 4)),
        turn(AT),
        cc(c(10, 1), c(680, 122)),
        request(AT, "", c(15, 3)),
        turn(AT),
        request(AT, "upgraded", c(25, 5)),
        cc(c(25, 5), c(720, 130)),
        request(AT, "", c(10, 1)),
        cc(c(10, 1), c(730, 131)),
        cc(c(10, 1), c(730, 131)),
    ]);
    assert_eq!(billed(&lines).await, (420, 66));
}

#[tokio::test]
async fn ledger_response_ids_are_deduplicated_within_a_session() {
    let record = request(AT, "shared-id", c(80, 10));
    let mut first = head();
    first.extend([
        record.clone(),
        turn(AT),
        request(AT, "", c(10, 1)),
        record.clone(),
        turn(AT),
        cc(c(20, 2), c(110, 13)),
    ]);
    let mut copy = head();
    copy.push(record.clone());
    let other = [meta("other", AT, json!({})), turn(AT), record];
    let actual = buckets(&[&first, &copy, &other]).await;
    assert_eq!(actual.len(), 1);
    assert_eq!(tokens(&actual[0]), (190, 23));
}

#[tokio::test]
async fn reconciles_interrupted_requests_under_their_original_model_and_day() {
    let before = "2026-08-01T23:59:50Z";
    let after = "2026-08-02T00:00:02Z";
    let mut changed_model = turn(after);
    changed_model["payload"]["model"] = json!("gpt-6-astra");
    let lines = [
        meta("session-a", before, json!({})),
        turn(before),
        request(before, "", c(100, 20)),
        stamped(before, cc(c(100, 20), c(100, 20))),
        request("2026-08-01T23:59:59Z", "", c(150, 10)),
        request("2026-08-02T00:00:01Z", "", c(50, 5)),
        changed_model,
        request(after, "", c(50, 5)),
        request("2026-08-02T00:00:04Z", "", c(30, 5)),
        turn("2026-08-02T00:00:05Z"),
        request("2026-08-02T00:00:06Z", "", c(200, 30)),
        stamped("2026-08-02T00:00:07Z", cc(c(200, 30), c(580, 75))),
    ];
    let actual = buckets(&[&lines]).await;
    let bucket_tokens = |day: &str, model: &str| {
        tokens(
            actual
                .iter()
                .find(|bucket| bucket["day"] == day && bucket["model"] == model)
                .unwrap(),
        )
    };
    assert_eq!(actual.len(), 3);
    assert_eq!(bucket_tokens("2026-08-01", "gpt-5.6-sol"), (250, 30));
    assert_eq!(bucket_tokens("2026-08-02", "gpt-5.6-sol"), (250, 35));
    assert_eq!(bucket_tokens("2026-08-02", "gpt-6-astra"), (80, 10));
}

#[tokio::test]
async fn attributes_a_matching_snapshot_to_the_anonymous_request() {
    let before = "2026-08-01T23:59:50Z";
    let after = "2026-08-02T00:00:02Z";
    let mut changed_model = turn(after);
    changed_model["payload"]["model"] = json!("gpt-6-astra");
    let lines = [
        meta("session-a", before, json!({})),
        turn(before),
        request(before, "first", c(100, 20)),
        turn(before),
        request("2026-08-01T23:59:59Z", "", c(20, 2)),
        changed_model,
        stamped(after, cc(c(20, 2), c(120, 22))),
    ];
    let actual = buckets(&[&lines]).await;
    assert_eq!(actual.len(), 1);
    assert_eq!(actual[0]["day"], "2026-08-01");
    assert_eq!(actual[0]["model"], "gpt-5.6-sol");
    assert_eq!(tokens(&actual[0]), (120, 22));
}

#[tokio::test]
async fn bills_subagent_requests_after_the_rolling_copy_gap() {
    let spawn = "2026-08-01T05:00:00.000Z";
    let first = "2026-08-01T05:00:00.900Z";
    let second = "2026-08-01T05:00:01.800Z";
    let real = "2026-08-01T05:00:02.800Z";
    let lines = [
        meta(
            "child",
            spawn,
            json!({"source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent"}}}}),
        ),
        turn(spawn),
        stamped(first, cc(c(100, 10), c(100, 10))),
        stamped(second, cc(c(200, 20), c(300, 30))),
        stamped(real, cc(c(20, 2), c(320, 32))),
        stamped("2026-08-01T05:00:02.900Z", cc(c(10, 1), c(330, 33))),
    ];
    assert_eq!(billed(&lines).await, (30, 3));
}

#[tokio::test]
async fn copied_rollouts_keep_distinct_equal_snapshot_requests() {
    let mut lines = head();
    lines.extend([cc(c(100, 20), c(100, 20)), cc(c(100, 20), c(200, 40))]);
    let actual = buckets(&[&lines, &lines]).await;
    assert_eq!(actual.len(), 1);
    assert_eq!(tokens(&actual[0]), (200, 40));
}

//! `server.getUsageSummary` and `server.refreshUsageRates` over the WebSocket: temporary
//! transcripts and an injected price list, checked against T3's schema and the error frames a real
//! server sent (`fixtures/ws/oracle/usage.json`, captured by `usage_oracle.rs`).

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kiln_protocol::auth::AuthScope;
use kiln_server::usage::PriceSource;
use serde_json::{Value, json};
use support::{Harness, Rpc, fake_provider::FakeProvider, ws_schema_validator};

fn oracle_fixture() -> Value {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/oracle/usage.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A LiteLLM-shaped list, in dollars per token.
fn price_list() -> Value {
    json!({
        "claude-opus-5-5": {
            "input_cost_per_token": 4e-6, "output_cost_per_token": 20e-6,
            "cache_read_input_token_cost": 0.4e-6, "cache_creation_input_token_cost": 5e-6,
            "cache_creation_input_token_cost_above_1hr": 8e-6,
        },
        "openai/gpt-6-luna": {
            "input_cost_per_token": 1e-6, "output_cost_per_token": 10e-6,
            "cache_read_input_token_cost": 0.1e-6,
        },
    })
}

#[derive(Debug, Default)]
struct Prices {
    list: Option<Value>,
    fetches: AtomicUsize,
}

#[async_trait::async_trait]
impl PriceSource for Prices {
    async fn fetch(&self) -> Option<Value> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.list.clone()
    }
}

struct Server {
    harness: Harness,
    prices: Arc<Prices>,
}

impl Server {
    async fn start() -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), Some(price_list())).await
    }

    async fn start_in(home: tempfile::TempDir, list: Option<Value>) -> Self {
        let prices = Arc::new(Prices {
            list,
            ..Prices::default()
        });
        let source = prices.clone();
        let harness = Harness::start_fake_in_with(home, &FakeProvider::new(), move |options| {
            options.usage_prices = source;
        })
        .await;
        Self { harness, prices }
    }

    fn claude(&self) -> PathBuf {
        self.harness.home.path().join("agents/.claude/projects")
    }

    fn codex(&self) -> PathBuf {
        self.harness.home.path().join("agents/.codex/sessions")
    }
}

fn write(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: Vec<String> = lines.iter().map(Value::to_string).collect();
    std::fs::write(path, text.join("\n")).unwrap();
}

/// `tokens`: input, cache read, cache write, output.
fn assistant(id: &str, at: &str, model: &str, tokens: [u64; 4]) -> Value {
    let [input, read, write, output] = tokens;
    json!({"type": "assistant", "timestamp": at, "requestId": format!("req-{id}"),
           "sessionId": "s1",
           "message": {"id": id, "model": model, "usage": {
               "input_tokens": input, "cache_read_input_tokens": read,
               "cache_creation_input_tokens": write, "output_tokens": output}}})
}

fn codex_turn(at: &str, model: &str) -> [Value; 3] {
    [
        json!({"type": "session_meta", "payload": {"id": "c1"}}),
        json!({"type": "turn_context", "payload": {"model": model}}),
        json!({"type": "event_msg", "timestamp": at,
               "payload": {"type": "token_count", "info": {"last_token_usage": {
                   "input_tokens": 1000, "cached_input_tokens": 400,
                   "output_tokens": 50, "reasoning_output_tokens": 20}}}}),
    ]
}

fn days(since: &str, until: &str) -> Value {
    json!({"sinceDay": since, "untilDay": until, "timeZone": "UTC"})
}

fn hours(since: &str, until: &str) -> Value {
    json!({"sinceDay": &since[..10], "untilDay": &until[..10], "timeZone": "UTC",
           "resolution": "hour", "sinceTime": since, "untilTime": until})
}

/// A summary, which must satisfy T3's schema.
async fn summary(rpc: &mut Rpc, input: Value) -> Value {
    let summary = rpc.ok("server.getUsageSummary", input).await;
    let errors: Vec<String> = ws_schema_validator("UsageSummary")
        .iter_errors(&summary)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{errors:?}: {summary}");
    summary
}

fn bucket<'a>(summary: &'a Value, model: &str) -> &'a Value {
    summary["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["model"] == model)
        .unwrap_or_else(|| panic!("no {model} bucket: {summary}"))
}

fn near(value: &Value, expected: f64) {
    let value = value
        .as_f64()
        .unwrap_or_else(|| panic!("not a number: {value}"));
    assert!((value - expected).abs() < 1e-9, "{value} != {expected}");
}

#[tokio::test]
async fn transcripts_become_priced_day_buckets() {
    let server = Server::start().await;
    let mut one_hour = assistant(
        "m1",
        "2026-12-02T10:00:00Z",
        "claude-opus-5-5",
        [10, 1_000_000, 100_000, 1_000],
    );
    one_hour["message"]["usage"]["cache_creation"] = json!({"ephemeral_1h_input_tokens": 40_000});
    write(
        &server.claude().join("proj/s1.jsonl"),
        &[
            one_hour,
            assistant(
                "m3",
                "2026-12-02T11:00:00Z",
                "claude-mystery-1",
                [7, 0, 0, 3],
            ),
            assistant(
                "m4",
                "2026-11-20T10:00:00Z",
                "claude-opus-5-5",
                [9, 0, 0, 9],
            ),
            json!({"type": "user", "timestamp": "2026-12-02T11:00:00Z"}),
        ],
    );
    write(
        &server.codex().join("2026/12/02/rollout-a.jsonl"),
        &codex_turn("2026-12-02T09:00:00Z", "gpt-6-luna"),
    );
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-01", "2026-12-02")).await;

    assert_eq!(summary["contractVersion"], 6);
    let claude = bucket(&summary, "claude-opus-5-5");
    assert_eq!(claude["records"], 1);
    assert_eq!(claude["costSource"], "modelPriced");
    // 10×$4 + 1M×$0.4 + (60k×$5 + 40k×$8) + 1k×$20, per million.
    near(&claude["costUsd"], 0.00004 + 0.4 + 0.62 + 0.02);
    near(&claude["categoryCostUsd"]["cacheWrite"], 0.62);
    near(&claude["cacheSavingsUsd"], 3.6);
    // The prefixed LiteLLM name prices the bare one; cached input is part of Codex's input.
    let codex = bucket(&summary, "gpt-6-luna");
    assert_eq!(codex["provider"], "codex");
    assert_eq!(codex["totals"]["uncachedInputTokens"], 600);
    assert_eq!(codex["totals"]["reasoningTokens"], 20);
    near(
        &codex["costUsd"],
        600.0 * 1e-6 + 400.0 * 0.1e-6 + 50.0 * 10e-6,
    );
    let unknown = bucket(&summary, "claude-mystery-1");
    assert_eq!(unknown["costSource"], "unpriced");
    assert_eq!(unknown["unpricedTokens"], 10);
    assert!(unknown.get("categoryCostUsd").is_none());
    assert_eq!(summary["pricing"]["status"], "fresh");
    assert_eq!(summary["pricing"]["knownModels"], 3);

    // The captured real summary carries the same keys.
    let captured = &oracle_fixture()["summary"]["Ok"];
    let keys = |v: &Value| -> Vec<String> { v.as_object().unwrap().keys().cloned().collect() };
    for key in keys(&captured["buckets"][0]) {
        assert!(claude.get(&key).is_some(), "bucket key {key} missing");
    }
    assert_eq!(keys(&summary["sources"][0]), keys(&captured["sources"][0]));
}

#[tokio::test]
async fn copies_of_a_message_count_once_at_their_largest() {
    let server = Server::start().await;
    let at = "2026-12-02T10:00:00Z";
    write(
        &server.claude().join("proj/s1.jsonl"),
        &[
            assistant("m1", at, "claude-opus-5-5", [10, 5, 0, 1]),
            assistant("m1", at, "claude-opus-5-5", [10, 5, 0, 900]),
        ],
    );
    // A resumed session copies the message into another file.
    write(
        &server.claude().join("proj/s2.jsonl"),
        &[assistant("m1", at, "claude-opus-5-5", [12, 5, 0, 900])],
    );
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    let only = bucket(&summary, "claude-opus-5-5");
    assert_eq!(only["records"], 1);
    assert_eq!(only["totals"]["uncachedInputTokens"], 12);
    assert_eq!(only["totals"]["outputTokens"], 900);
    assert_eq!(summary["sources"][0]["distinctSessions"], 1);
    assert_eq!(summary["sources"][0]["scannedFiles"], 2);
}

#[tokio::test]
async fn skipped_records_make_a_source_partial() {
    let server = Server::start().await;
    let file = server.claude().join("proj/s1.jsonl");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    // The last line has no newline yet: the agent is still writing it.
    std::fs::write(&file, "{not json}\n{\"type\": \"assist").unwrap();
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    let source = &summary["sources"][0];
    assert_eq!(source["status"], "partial");
    assert_eq!(source["malformedRecords"], 1);
    assert_eq!(
        source["message"],
        "1 malformed or inconsistent usage record(s) were skipped; usage may be incomplete."
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_transcript_that_cannot_be_read_makes_a_source_partial() {
    use std::os::unix::fs::PermissionsExt as _;
    let server = Server::start().await;
    let folder = server.claude().join("locked");
    std::fs::create_dir_all(&folder).unwrap();
    let mode =
        |mode| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    mode(0o755);
    let source = &summary["sources"][0];
    assert_eq!(source["status"], "partial");
    assert_eq!(
        source["message"],
        "1 transcript path(s) could not be read; usage may be incomplete."
    );
}

#[tokio::test]
async fn a_changed_transcript_is_read_again() {
    let server = Server::start().await;
    let file = server.claude().join("proj/s1.jsonl");
    let first = assistant(
        "m1",
        "2026-12-02T10:00:00Z",
        "claude-opus-5-5",
        [1, 0, 0, 1],
    );
    write(&file, std::slice::from_ref(&first));
    let mut rpc = server.harness.rpc().await;
    let before = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(bucket(&before, "claude-opus-5-5")["records"], 1);
    write(
        &file,
        &[
            first,
            assistant(
                "m2",
                "2026-12-02T11:00:00Z",
                "claude-opus-5-5",
                [1, 0, 0, 1],
            ),
        ],
    );
    let after = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(bucket(&after, "claude-opus-5-5")["records"], 2);
}

#[tokio::test]
async fn hours_are_counted_from_since_time() {
    let server = Server::start().await;
    write(
        &server.claude().join("proj/s1.jsonl"),
        &[
            assistant(
                "m1",
                "2026-12-02T09:10:00Z",
                "claude-opus-5-5",
                [1, 0, 0, 1],
            ),
            assistant(
                "m2",
                "2026-12-02T10:16:00Z",
                "claude-opus-5-5",
                [1, 0, 0, 1],
            ),
            assistant(
                "m3",
                "2026-12-02T10:17:00Z",
                "claude-opus-5-5",
                [1, 0, 0, 1],
            ),
        ],
    );
    let mut rpc = server.harness.rpc().await;
    let summary = summary(
        &mut rpc,
        hours("2026-12-01T10:17:00.000Z", "2026-12-02T10:17:00.000Z"),
    )
    .await;
    let starts: Vec<&str> = summary["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["hourStart"].as_str().unwrap())
        .collect();
    // 09:10 is in the hour from 08:17; the record at `untilTime` is outside.
    assert_eq!(
        starts,
        ["2026-12-02T08:17:00.000Z", "2026-12-02T09:17:00.000Z"]
    );
}

#[tokio::test]
async fn bad_windows_are_refused_with_t3s_wording() {
    let server = Server::start().await;
    let mut rpc = server.harness.rpc().await;
    let captured = rpc
        .call("server.getUsageSummary", days("2026-12-03", "2026-12-02"))
        .await
        .unwrap_err();
    assert_eq!(captured, oracle_fixture()["invalidWindow"]["Err"]);
    let mut refused = async |input: Value| {
        let failure = rpc.call("server.getUsageSummary", input).await.unwrap_err();
        failure["cause"][0]["error"].clone()
    };
    let length = "Hourly usage window must be greater than zero and at most 24 hours";
    for (since, until) in [
        ("2026-12-02T10:00:00Z", "2026-12-02T10:00:00Z"),
        ("2026-12-02T10:00:00Z", "2026-12-02T09:00:00Z"),
        ("2026-12-01T10:00:00Z", "2026-12-02T10:01:00Z"),
    ] {
        let error = refused(hours(since, until)).await;
        assert_eq!(error["detail"], length, "{since}..{until}");
        assert_eq!(error["reason"], "invalidWindow");
    }
    let mut missing = hours("2026-12-02T09:00:00Z", "2026-12-02T10:00:00Z");
    missing.as_object_mut().unwrap().remove("untilTime");
    assert_eq!(
        refused(missing).await["detail"],
        "Hourly usage requires valid sinceTime and untilTime instants"
    );
    let mut nowhere = days("2026-12-02", "2026-12-02");
    nowhere["timeZone"] = json!("Mars/Base");
    assert_eq!(refused(nowhere).await["reason"], "invalidWindow");
    // A refused read fetches no prices.
    assert_eq!(server.prices.fetches.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn sources_name_the_machine_and_the_real_folder() {
    let server = Server::start().await;
    let real = server.harness.home.path().join("elsewhere");
    write(&real.join("p/s.jsonl"), &[]);
    std::fs::create_dir_all(server.claude().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, server.claude()).unwrap();
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;

    let host = std::fs::read_to_string(server.harness.home.path().join("usage-host-id")).unwrap();
    let host = host.trim();
    assert!(!host.is_empty());
    let sources = summary["sources"].as_array().unwrap();
    let claude = &sources[0]["fingerprint"];
    assert_eq!(claude["hostId"], host);
    assert_eq!(
        claude["resolvedHomePath"],
        std::fs::canonicalize(&real).unwrap().display().to_string()
    );
    let volume = claude["volumeId"].as_str().unwrap();
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::metadata(&real).unwrap();
        assert_eq!(volume, format!("{}:{}", metadata.dev(), metadata.ino()));
    }
    // Every source, read or not, names a folder; one that is absent has no volume.
    for source in &sources[1..] {
        assert_eq!(source["status"], "missing");
        assert_eq!(source["fingerprint"]["volumeId"], "");
        let path = source["fingerprint"]["resolvedHomePath"].as_str().unwrap();
        assert!(path.starts_with('/'), "{source}");
    }
    assert_eq!(sources.len(), 6);
}

#[tokio::test]
async fn the_host_id_is_kept_once_written() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("usage-host-id"), "the-old-name\n").unwrap();
    let server = Server::start_in(home, Some(price_list())).await;
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(
        summary["sources"][0]["fingerprint"]["hostId"],
        "the-old-name"
    );
}

#[tokio::test]
async fn with_no_price_list_everything_is_unpriced() {
    let server = Server::start_in(tempfile::tempdir().unwrap(), None).await;
    write(
        &server.claude().join("proj/s1.jsonl"),
        &[assistant(
            "m1",
            "2026-12-02T10:00:00Z",
            "claude-opus-5-5",
            [1, 0, 0, 1],
        )],
    );
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(summary["pricing"]["status"], "unavailable");
    assert_eq!(summary["pricing"]["fetchedAt"], Value::Null);
    assert_eq!(
        bucket(&summary, "claude-opus-5-5")["costSource"],
        "unpriced"
    );
}

#[tokio::test]
async fn a_stale_price_list_is_used_when_no_new_one_can_be_had() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("usage-model-rates.json"),
        json!({"fetchedAtMs": 0, "document": price_list()}).to_string(),
    )
    .unwrap();
    let server = Server::start_in(home, None).await;
    let mut rpc = server.harness.rpc().await;
    let summary = summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(summary["pricing"]["status"], "cached");
    assert_eq!(summary["pricing"]["knownModels"], 3);
    assert_eq!(server.prices.fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refreshing_prices_fetches_at_most_once_a_minute_and_keeps_the_list() {
    let server = Server::start().await;
    let mut rpc = server.harness.rpc().await;
    let pricing = rpc.ok("server.refreshUsageRates", json!({})).await;
    assert!(
        ws_schema_validator("UsagePricing").is_valid(&pricing),
        "{pricing}"
    );
    assert_eq!(pricing["status"], "fresh");
    rpc.ok("server.refreshUsageRates", json!({})).await;
    summary(&mut rpc, days("2026-12-02", "2026-12-02")).await;
    assert_eq!(server.prices.fetches.load(Ordering::SeqCst), 1);

    // The list outlives the server.
    let home = server.harness.stop().await;
    let server = Server::start_in(home, None).await;
    let mut rpc = server.harness.rpc().await;
    let pricing = rpc.ok("server.refreshUsageRates", json!({})).await;
    assert_eq!(pricing["knownModels"], 3);
}

#[tokio::test]
async fn usage_needs_diagnostics_access() {
    let server = Server::start().await;
    let code = server
        .harness
        .pair(Some(vec![AuthScope::OrchestrationRead]));
    let token = server.harness.exchange(&code).await;
    let ticket = server.harness.ticket(&token).await;
    let mut rpc = Rpc::new(server.harness.connect(&ticket, "").await);
    for (method, input) in [
        ("server.getUsageSummary", days("2026-12-02", "2026-12-02")),
        ("server.refreshUsageRates", json!({})),
    ] {
        let denied = rpc.call(method, input).await.unwrap_err();
        let denied = &denied["cause"][0]["error"];
        assert_eq!(denied["requiredPermission"], "diagnostics:read", "{denied}");
    }
}

fn usage_server_settings(home: &Path, instances: Value) {
    std::fs::write(
        home.join("settings.json"),
        json!({"providerInstances": instances}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn antigravity_history_counts_a_conversation_once() {
    let home = tempfile::tempdir().unwrap();
    usage_server_settings(
        home.path(),
        json!({"antigravity":{"driver":"antigravity","enabled":true}}),
    );
    let root = home.path().join("agents/.gemini/antigravity/conversations");
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("conversation.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE gen_metadata (idx INTEGER, data BLOB); CREATE TABLE steps (idx INTEGER, metadata BLOB)").unwrap();
    // Derived from T3's antigravityUsageReader tests: the step and generation
    // share a response ID, and the retry belongs to a different model.
    let usage = [16, 100, 24, 40, 32, 5, 40, 20, 72, 10, 90, 1, b'r'];
    let generation = [vec![24, 246, 1, 34, usage.len() as u8], usage.to_vec()].concat();
    let wrapper = [vec![10, generation.len() as u8], generation].concat();
    let retry = vec![226, 1, 9, 18, 7, 8, 130, 8, 16, 12, 24, 3];
    let step = [vec![74, usage.len() as u8], usage.to_vec(), retry].concat();
    db.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&wrapper])
        .unwrap();
    db.execute("INSERT INTO steps VALUES (0, ?1)", [&step])
        .unwrap();
    // A later conversation can supply the name of an enum unknown to the offline map.
    let name = b"Gemini 9 Pro";
    let learned = [vec![24, 208, 15, 154, 1, name.len() as u8], name.to_vec()].concat();
    let learned_db = rusqlite::Connection::open(root.join("later.db")).unwrap();
    learned_db
        .execute_batch("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)")
        .unwrap();
    let learned = [vec![10, learned.len() as u8], learned].concat();
    learned_db
        .execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&learned])
        .unwrap();
    let anonymous: &[u8] = &[10, 7, 24, 208, 15, 34, 2, 16, 31];
    db.execute("INSERT INTO gen_metadata VALUES (1, ?1)", [anonymous])
        .unwrap();
    drop(learned_db);
    drop(db);
    let harness =
        Harness::start_fake_drivers_in(home, &FakeProvider::new(), &["antigravity"]).await;
    let mut rpc = harness.rpc().await;
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let usage = summary(&mut rpc, days(&today, &today)).await;
    let buckets = usage["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 3);
    let learned = buckets
        .iter()
        .find(|bucket| bucket["model"] == "gemini-9-pro")
        .unwrap();
    assert_eq!(learned["totals"]["uncachedInputTokens"], 31);
    let main = buckets
        .iter()
        .find(|bucket| bucket["model"] == "gemini-2.5-pro")
        .unwrap();
    assert_eq!(
        main["totals"],
        json!({
            "uncachedInputTokens":100, "cachedInputTokens":20, "cacheCreationTokens":5,
            "outputTokens":40, "reasoningTokens":10,
        })
    );
    assert_eq!(main["records"], 1);
    let retry = buckets
        .iter()
        .find(|bucket| bucket["model"] == "claude-opus-4-6")
        .unwrap();
    assert_eq!(retry["totals"]["uncachedInputTokens"], 12);
}

#[tokio::test]
async fn vibe_journals_keep_distinct_homes_and_report_partial_coverage() {
    let home = tempfile::tempdir().unwrap();
    let shared = home.path().join("shared");
    let separate = home.path().join("separate");
    let missing = home.path().join("missing");
    let instance = |home: &Path| json!({"driver":"vibe","enabled":true,"config":{"homePath":home}});
    usage_server_settings(
        home.path(),
        json!({
            "vibe": instance(&shared), "vibe_shared": instance(&shared),
            "vibe_separate": instance(&separate), "vibe_missing": instance(&missing)
        }),
    );
    // Shape from Vibe 3.2.3's unified recovery journal, with conversation data removed.
    let projection = json!({"type":"projection_delta","payload":{
        "session_api":{"agent_config":{"completion":{"model":"devstral-2"}}}
    }});
    let completion = json!({"type":"core_input","payload":{"input":{
        "determinism":{"time_unix_ms":1797327055167_i64},
        "command":{"type":"completion_succeeded","action_id":"request-1","result":{"usage":{
            "input_tokens":12666,"cached_input_tokens":8064,"output_tokens":43,
            "cache_write_tokens":0,"reasoning_tokens":0,"total_tokens":12709
        }}}
    }}});
    write(
        &shared.join("logs/session/unified/session-a/journal/0000000000000001.jsonl"),
        &[projection.clone(), completion.clone(), completion.clone()],
    );
    write(
        &separate.join("logs/session/unified/session-b/journal/0000000000000001.jsonl"),
        &[projection, completion.clone()],
    );
    write(
        &separate.join("logs/session/unified/partial/journal/0000000000000001.jsonl"),
        &[completion],
    );
    write(
        &home
            .path()
            .join("agents/.claude/projects/demo/session.jsonl"),
        &[assistant(
            "claude-1",
            "2026-12-15T11:00:00Z",
            "claude-opus-5-5",
            [10, 0, 0, 5],
        )],
    );
    let harness =
        Harness::start_fake_drivers_in(home, &FakeProvider::new(), &["vibe", "claudeAgent"]).await;
    let mut rpc = harness.rpc().await;
    let input = days("2026-12-15", "2026-12-15");
    for _ in 0..2 {
        let usage = summary(&mut rpc, input.clone()).await;
        let buckets = usage["buckets"].as_array().unwrap();
        assert_eq!(buckets.len(), 3);
        let claude = bucket(&usage, "claude-opus-5-5");
        assert_eq!(claude["provider"], "claude");
        assert_eq!(claude["totals"]["outputTokens"], 5);
        for bucket in buckets.iter().filter(|bucket| bucket["provider"] == "vibe") {
            assert_eq!(bucket["model"], "devstral-2");
            assert_eq!(bucket["records"], 1);
            assert_eq!(bucket["totals"]["uncachedInputTokens"], 4602);
            assert_eq!(bucket["totals"]["cachedInputTokens"], 8064);
            assert_eq!(bucket["costSource"], "unpriced");
        }
        let sources: Vec<_> = usage["sources"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|source| source["fingerprint"]["provider"] == "vibe")
            .collect();
        assert_eq!(sources.len(), 3);
        for status in ["ok", "partial", "missing"] {
            assert!(sources.iter().any(|source| source["status"] == status));
        }
    }
    let mut filtered = input;
    filtered["modelFilter"] = json!({"exclude":[
        {"provider":"vibe","model":"devstral-2"},
        {"provider":"vibe","model":"devstral-2"}
    ]});
    let filtered = summary(&mut rpc, filtered).await;
    assert_eq!(filtered["buckets"].as_array().unwrap().len(), 1);
    assert_eq!(bucket(&filtered, "claude-opus-5-5")["provider"], "claude");
    assert_eq!(
        filtered["modelFilter"],
        json!({"exclude":[{"provider":"vibe","model":"devstral-2"}]})
    );
    assert!(
        filtered["sources"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|source| source["fingerprint"]["provider"] == "vibe")
            .all(|source| source["distinctSessions"] == 0)
    );
}

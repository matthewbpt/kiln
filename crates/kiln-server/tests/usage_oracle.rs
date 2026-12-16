//! Captures the usage frames of a REAL T3 server (ignored by default; needs `~/.t3/bin/t3`):
//! the config's provider `usageLimits`, `server.getUsageSummary` and `server.refreshUsageRates`.
//! Usage files are read only when the account allows it, so the summary of a fresh base dir
//! lists `accessRequests` and reads nothing.
//!
//! `cargo test -p kiln-server --test usage_oracle -- --ignored --nocapture`
//!
//! Prints one JSON line per frame, for pasting into `docs/reference/fixtures/ws/oracle/usage.json`.

mod support;

use serde_json::{Value, json};
use support::oracle::{Oracle, t3_cli};

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_usage_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let show = |label: &str, value: &Value| println!("{label}: {value}");

    let config = rpc.call("server.getConfig", json!({})).await;
    if let Ok(config) = &config {
        for provider in config["providers"].as_array().into_iter().flatten() {
            show(
                &format!("provider {}", provider["instanceId"]),
                &json!({"driver": provider["driver"], "usageLimits": provider["usageLimits"],
                        "enabled": provider["enabled"], "auth": provider["auth"]}),
            );
        }
    } else {
        show("getConfig", &json!(config));
    }
    show(
        "summary",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-11-25", "untilDay": "2026-12-02",
                       "timeZone": "UTC", "awaitRefresh": true})
            )
            .await
        ),
    );
    show(
        "summary-hourly",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-12-02", "untilDay": "2026-12-02",
                       "timeZone": "Europe/London", "resolution": "hour"})
            )
            .await
        ),
    );
    show(
        "summary-invalid-window",
        &json!(
            rpc.call(
                "server.getUsageSummary",
                json!({"sinceDay": "2026-12-03", "untilDay": "2026-12-02", "timeZone": "UTC"})
            )
            .await
        ),
    );
    show(
        "refreshRates",
        &json!(rpc.call("server.refreshUsageRates", json!({})).await),
    );
}

/// Both servers over the same synthetic transcripts under a temporary `HOME` agree on daily and
/// hourly buckets, totals and fingerprints. Both fetch the public price list.
#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3) and the network"]
async fn kiln_and_t3_agree_over_the_same_transcripts() {
    let Some(cli) = t3_cli() else { return };
    let home = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(home.path()).unwrap();
    let write = |path: &str, lines: &[Value]| {
        let path = home.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, text).unwrap();
    };
    let now = chrono::Utc::now();
    let ago = |hours: i64| {
        (now - chrono::Duration::hours(hours)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    let assistant = |id: &str, at: String, output: u64| {
        json!({"type": "assistant", "timestamp": at, "sessionId": "session-a",
               "requestId": format!("req-{id}"),
               "message": {"id": id, "model": "claude-opus-4-5", "usage": {
                   "input_tokens": 1200, "cache_read_input_tokens": 250_000,
                   "cache_creation_input_tokens": 3000, "output_tokens": output,
                   "cache_creation": {"ephemeral_1h_input_tokens": 1000}}}})
    };
    write(
        ".claude/projects/demo/session-a.jsonl",
        &[
            assistant("m1", ago(1), 100),
            assistant("m1", ago(1), 900),
            assistant("m2", ago(20), 500),
            assistant("m3", ago(72), 500),
        ],
    );
    let count = |input: u64, cached: u64, output: u64| {
        json!({"input_tokens": input, "cached_input_tokens": cached, "output_tokens": output,
               "reasoning_output_tokens": 10, "total_tokens": input + output})
    };
    write(
        ".codex/sessions/2026/rollout-b.jsonl",
        &[
            json!({"type": "session_meta", "timestamp": ago(3),
                   "payload": {"id": "session-b", "model_provider": "openai"}}),
            json!({"type": "turn_context", "timestamp": ago(3),
                   "payload": {"model": "gpt-5.1-codex", "turn_id": "t1"}}),
            json!({"type": "event_msg", "timestamp": ago(3), "payload": {"type": "token_count",
                   "info": {"last_token_usage": count(5000, 4000, 200),
                            "total_token_usage": count(5000, 4000, 200)}}}),
        ],
    );

    let agy = home.join(".gemini/antigravity/conversations");
    std::fs::create_dir_all(&agy).unwrap();
    let db = rusqlite::Connection::open(agy.join("sample.db")).unwrap();
    db.execute_batch("CREATE TABLE gen_metadata (idx INTEGER, data BLOB)")
        .unwrap();
    let mut seconds = (now - chrono::Duration::hours(1)).timestamp() as u64;
    let mut stamp = vec![8];
    while seconds >= 128 {
        stamp.push((seconds as u8 & 127) | 128);
        seconds >>= 7;
    }
    stamp.push(seconds as u8);
    let mut generation = vec![
        24,
        246,
        1,
        34,
        6,
        16,
        100,
        24,
        20,
        40,
        10,
        74,
        (stamp.len() + 2) as u8,
        34,
        stamp.len() as u8,
    ];
    generation.extend(stamp);
    let metadata = [vec![10, generation.len() as u8], generation].concat();
    db.execute("INSERT INTO gen_metadata VALUES (0, ?1)", [&metadata])
        .unwrap();
    drop(db);

    let unset = [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GROK_HOME",
        "XDG_DATA_HOME",
        "ANTIGRAVITY_DATA_DIR",
    ];
    let t3_home = home.join("t3");
    let oracle =
        Oracle::start_with_env(cli, &[("HOME", &home), ("T3CODE_HOME", &t3_home)], &unset).await;
    // Cold price-list fetches can outlast the usual frame deadline.
    let mut socket = oracle.rpc().await.into_ws();
    socket.timeout = std::time::Duration::from_secs(30);
    let mut t3 = support::Rpc::new(socket);
    for instance in ["claudeAgent", "codex", "antigravity"] {
        t3.ok(
            "server.updateSettings",
            json!({"patch": {}, "providerInstanceMutation": {"operation": "create", "instanceId": instance,
                   "instance": {"driver": instance, "enabled": true, "usageAccess": "allowed"}}}),
        )
        .await;
    }

    let kiln_home = tempfile::tempdir().unwrap();
    std::fs::write(
        kiln_home.path().join("settings.json"),
        json!({
            "providerInstances":{"antigravity":{"driver":"antigravity","enabled":true}}
        })
        .to_string(),
    )
    .unwrap();
    let mut options = support::options(kiln_home.path());
    options.providers = kiln_server::providers::ProviderSetup::Drivers(vec![
        support::fake_provider::FakeProvider::new().driver_spec("antigravity"),
    ]);
    options.usage_roots = Some(kiln_server::usage::Roots::within(&home));
    options.usage_prices = std::sync::Arc::new(kiln_server::usage::LiteLlm);
    let app = kiln_server::App::open(options).unwrap();
    let registry = app.default_registry();
    let server = app.serve(registry).await.unwrap();
    let harness = support::Harness {
        home: kiln_home,
        base: format!("http://{}", server.local_addr()),
        server,
        http: reqwest::Client::new(),
    };
    let mut socket = harness.rpc().await.into_ws();
    socket.timeout = std::time::Duration::from_secs(30);
    let mut kiln = support::Rpc::new(socket);

    let minute = chrono::DateTime::from_timestamp(now.timestamp() / 60 * 60, 0).unwrap();
    let iso =
        |t: chrono::DateTime<chrono::Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let since = minute - chrono::Duration::hours(24);
    let day = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%d").to_string();
    let daily = json!({"sinceDay": day(now - chrono::Duration::days(6)), "untilDay": day(now),
                       "timeZone": "UTC", "awaitRefresh": true});
    let hourly = json!({"sinceDay": day(since), "untilDay": day(minute), "timeZone": "UTC",
                        "resolution": "hour", "sinceTime": iso(since), "untilTime": iso(minute),
                        "awaitRefresh": true});
    for (label, input) in [("daily", daily), ("hourly", hourly)] {
        let theirs = t3.ok("server.getUsageSummary", input.clone()).await;
        let ours = kiln.ok("server.getUsageSummary", input).await;
        println!("{label} t3: {theirs}");
        println!("{label} kiln: {ours}");
        let buckets = |s: &Value| -> Vec<Value> {
            let mut result: Vec<_> = s["buckets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| {
                    let cost = (b["costUsd"].as_f64().unwrap() * 1e6).round() / 1e6;
                    json!([
                        b["day"],
                        b["hourStart"],
                        b["provider"],
                        b["model"],
                        b["sourcePath"],
                        b["totals"],
                        cost,
                        b["costSource"],
                        b["records"],
                        b["sessions"]
                    ])
                })
                .collect();
            result.sort_by_key(Value::to_string);
            result
        };
        assert_eq!(buckets(&ours), buckets(&theirs), "{label} buckets");
        for provider in ["claude", "codex", "antigravity"] {
            let source = |s: &Value| {
                let source = s["sources"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|source| source["fingerprint"]["provider"] == provider)
                    .unwrap_or_else(|| panic!("no {provider} source in {s}"))
                    .clone();
                json!([
                    source["fingerprint"],
                    source["status"],
                    source["distinctSessions"]
                ])
            };
            assert_eq!(source(&ours), source(&theirs), "{label} {provider} source");
        }
    }
}

//! Captures the terminal RPC frames of a REAL T3 server (ignored by default; needs `~/.t3/bin/t3`).
//!
//! `cargo test -p kiln-server --test terminal_oracle -- --ignored --nocapture`
//!
//! Prints one JSON line per interesting frame, for pasting into
//! `docs/reference/fixtures/ws/terminal-session.oracle.jsonl`.

mod support;

use std::time::Duration;

use serde_json::json;
use support::oracle::{Oracle, t3_cli};

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_terminal_frames() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path().canonicalize().unwrap().display().to_string();
    let show = |label: &str, value: &serde_json::Value| println!("{label}: {value}");

    let opened = rpc
        .call(
            "terminal.open",
            json!({"threadId": "t-1", "terminalId": "term-1", "cwd": cwd, "cols": 80, "rows": 24}),
        )
        .await;
    show("open", &json!(opened));

    let stream = rpc
        .subscribe(
            "terminal.attach",
            json!({"threadId": "t-1", "terminalId": "term-1", "cols": 100, "rows": 30}),
        )
        .await;
    for item in rpc.collect(stream, Duration::from_secs(2)).await {
        show("attach", &item);
    }
    let w = rpc
        .call(
            "terminal.write",
            json!({"threadId": "t-1", "terminalId": "term-1", "data": "printf 'h%s\\n' i\n"}),
        )
        .await;
    show("write", &json!(w));
    for item in rpc.collect(stream, Duration::from_secs(2)).await {
        show("attach", &item);
    }
    let r = rpc
        .call(
            "terminal.resize",
            json!({"threadId": "t-1", "terminalId": "term-1", "cols": 90, "rows": 20}),
        )
        .await;
    show("resize", &json!(r));
    for item in rpc.collect(stream, Duration::from_secs(1)).await {
        show("attach", &item);
    }
    let r = rpc
        .call(
            "terminal.clear",
            json!({"threadId": "t-1", "terminalId": "term-1"}),
        )
        .await;
    show("clear", &json!(r));
    for item in rpc.collect(stream, Duration::from_secs(1)).await {
        show("attach", &item);
    }
    let meta = rpc.subscribe("subscribeTerminalMetadata", json!({})).await;
    for item in rpc.collect(meta, Duration::from_secs(1)).await {
        show("meta", &item);
    }
    let observe = rpc
        .subscribe(
            "terminal.observe",
            json!({"threadId": "t-1", "terminalId": "term-1"}),
        )
        .await;
    for item in rpc.collect(observe, Duration::from_secs(1)).await {
        show("observe", &item);
    }
    // Errors.
    show(
        "write-unknown",
        &json!(
            rpc.call(
                "terminal.write",
                json!({"threadId": "t-1", "terminalId": "nope", "data": "x"})
            )
            .await
        ),
    );
    show(
        "resize-unknown",
        &json!(
            rpc.call(
                "terminal.resize",
                json!({"threadId": "t-1", "terminalId": "nope", "cols": 80, "rows": 24})
            )
            .await
        ),
    );
    show(
        "clear-unknown",
        &json!(
            rpc.call(
                "terminal.clear",
                json!({"threadId": "t-1", "terminalId": "nope"})
            )
            .await
        ),
    );
    show(
        "close-unknown",
        &json!(
            rpc.call(
                "terminal.close",
                json!({"threadId": "t-1", "terminalId": "nope"})
            )
            .await
        ),
    );
    show(
        "open-badcwd",
        &json!(
            rpc.call(
                "terminal.open",
                json!({"threadId": "t-1", "terminalId": "term-2", "cwd": "/definitely/not/here"})
            )
            .await
        ),
    );
    show(
        "open-file-cwd",
        &json!(
            rpc.call(
                "terminal.open",
                json!({"threadId": "t-1", "terminalId": "term-2", "cwd": "/etc/hosts"})
            )
            .await
        ),
    );
    let bad = rpc
        .subscribe(
            "terminal.observe",
            json!({"threadId": "t-1", "terminalId": "nope"}),
        )
        .await;
    let exit = rpc.exit(bad).await;
    show("observe-unknown", &exit);
    let bad = rpc
        .subscribe(
            "terminal.attach",
            json!({"threadId": "t-1", "terminalId": "nope"}),
        )
        .await;
    let exit = rpc.exit(bad).await;
    show("attach-nocwd", &exit);
    let bad = rpc
        .call(
            "terminal.open",
            json!({"threadId": "t-1", "terminalId": "x", "cwd": "/tmp", "cols": 0}),
        )
        .await;
    show("open-invalid", &json!(bad));

    // Exit and close.
    let w = rpc
        .call(
            "terminal.write",
            json!({"threadId": "t-1", "terminalId": "term-1", "data": "exit 3\n"}),
        )
        .await;
    show("write-exit", &json!(w));
    for item in rpc.collect(stream, Duration::from_secs(2)).await {
        show("attach", &item);
    }
    show(
        "write-exited",
        &json!(
            rpc.call(
                "terminal.write",
                json!({"threadId": "t-1", "terminalId": "term-1", "data": "x"})
            )
            .await
        ),
    );
    for item in rpc.collect(meta, Duration::from_millis(500)).await {
        show("meta", &item);
    }
    let c = rpc
        .call(
            "terminal.close",
            json!({"threadId": "t-1", "terminalId": "term-1"}),
        )
        .await;
    show("close", &json!(c));
    for item in rpc.collect(stream, Duration::from_secs(1)).await {
        show("attach", &item);
    }
    for item in rpc.collect(meta, Duration::from_millis(500)).await {
        show("meta", &item);
    }
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn capture_terminal_replay() {
    let Some(cli) = t3_cli() else { return };
    let oracle = Oracle::start(cli).await;
    let mut rpc = oracle.rpc().await;
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path().canonicalize().unwrap().display().to_string();
    let show = |label: &str, value: &serde_json::Value| println!("{label}: {value}");
    rpc.call(
        "terminal.open",
        json!({"threadId": "t-2", "terminalId": "term-1", "cwd": cwd, "env": {"PS1": "$ "}}),
    )
    .await
    .unwrap();
    rpc.call("terminal.write", json!({"threadId": "t-2", "terminalId": "term-1", "data": "printf 'a\\033[6nb\\033]11;?\\007c\\n'; echo done\n"})).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s1 = rpc
        .subscribe(
            "terminal.observe",
            json!({"threadId": "t-2", "terminalId": "term-1"}),
        )
        .await;
    for item in rpc.collect(s1, Duration::from_secs(1)).await {
        show("observe", &item);
    }
    let r = rpc
        .call(
            "terminal.open",
            json!({"threadId": "t-2", "terminalId": "term-1", "cwd": cwd}),
        )
        .await;
    show("reopen", &json!(r));
    // Close the whole thread.
    rpc.call(
        "terminal.open",
        json!({"threadId": "t-2", "terminalId": "term-2", "cwd": cwd}),
    )
    .await
    .unwrap();
    let meta = rpc.subscribe("subscribeTerminalMetadata", json!({})).await;
    for item in rpc.collect(meta, Duration::from_secs(1)).await {
        show("meta", &item);
    }
    show(
        "close-all",
        &json!(rpc.call("terminal.close", json!({"threadId": "t-2"})).await),
    );
    for item in rpc.collect(meta, Duration::from_secs(1)).await {
        show("meta", &item);
    }
    for item in rpc.collect(s1, Duration::from_secs(1)).await {
        show("observe", &item);
    }
    let st = rpc
        .subscribe(
            "terminal.attach",
            json!({"threadId": "t-2", "terminalId": "term-1", "resume": true}),
        )
        .await;
    for item in rpc.collect(st, Duration::from_secs(1)).await {
        show("attach-resume", &item);
    }
    let st = rpc
        .subscribe(
            "terminal.attach",
            json!({"threadId": "t-2", "terminalId": "term-1", "cwd": cwd}),
        )
        .await;
    for item in rpc.collect(st, Duration::from_secs(1)).await {
        show("attach-new", &item);
    }
}

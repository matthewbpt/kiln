use std::{os::unix::fs::PermissionsExt as _, time::Duration};

use serde_json::json;

use super::*;

struct Cli {
    dir: tempfile::TempDir,
    config: InstanceConfig,
}

impl Cli {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("cli");
        std::fs::write(&executable, format!("#!/bin/sh\nset -eu\n{script}")).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = InstanceConfig {
            binary_path: Some(executable),
            env: vec![
                ("GEMINI_HOME".into(), dir.path().display().to_string()),
                ("TTL1_TEST_DIR".into(), dir.path().display().to_string()),
            ],
            ..Default::default()
        };
        Self { dir, config }
    }

    async fn run(
        &self,
        driver: &str,
        model: &ModelSelection,
        images: &[Image],
        timeout: Duration,
    ) -> Result<Value, String> {
        generate(
            Provider {
                driver,
                config: &self.config,
                version: Some("0.150.0"),
                models: &[],
            },
            model,
            &Request {
                cwd: self.dir.path(),
                kiln_home: self.dir.path(),
                thread_source: "thread_title",
                prompt: "A private prompt",
                schema: &json!({"type": "object"}),
                images,
            },
            timeout,
        )
        .await
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }
}

#[tokio::test]
async fn claude_sends_images_on_stdin_and_retries_without_unsupported_persistence_flag() {
    let cli = Cli::new(
        r#"
printf '%s\n' "$@" >> "$TTL1_TEST_DIR/args"
printf '%s' "$PWD" > "$TTL1_TEST_DIR/cwd"
cat > "$TTL1_TEST_DIR/stdin"
if test ! -f "$TTL1_TEST_DIR/tried"; then
    touch "$TTL1_TEST_DIR/tried"
    echo "unknown option --no-session-persistence" >&2
    exit 1
fi
printf '%s\n' '{"type":"system"}' '{"type":"result","structured_output":{"title":"A Claude title"}}'
"#,
    );
    let path = cli.dir.path().join("image.png");
    std::fs::write(&path, [1, 2, 3]).unwrap();
    let model = ModelSelection::new("haiku")
        .with_option("effort", crate::models::OptionValue::Text("low".into()));
    let answer = cli
        .run(
            "claudeAgent",
            &model,
            &[Image {
                path,
                mime_type: "image/png".into(),
            }],
            TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(answer["title"], "A Claude title");
    let args = cli.read("args");
    for flag in [
        "--tools",
        "--strict-mcp-config",
        "--disable-slash-commands",
        "--effort\nlow",
        "disableAllHooks",
    ] {
        assert!(args.contains(flag), "{args}");
    }
    assert_eq!(args.matches("--no-session-persistence").count(), 1);
    assert!(!args.contains("A private prompt"));
    assert!(cli.read("cwd").ends_with("/thread-title-generation"));
    let stdin: Value = serde_json::from_str(&cli.read("stdin")).unwrap();
    assert_eq!(stdin["message"]["content"][0]["text"], "A private prompt");
    assert_eq!(stdin["message"]["content"][1]["source"]["data"], "AQID");
}

#[tokio::test]
async fn codex_uses_an_ephemeral_read_only_process_with_quoted_mcp_names_disabled() {
    let cli = Cli::new(
        r#"
printf '%s\n' "$@" >> "$TTL1_TEST_DIR/args"
case " $* " in
  *" mcp list --json "*) printf '%s' '[{"name":"example.dev","enabled":true}]'; exit 0 ;;
esac
while test "$#" -gt 0; do
    if test "$1" = "--output-last-message"; then
        shift
        printf '%s' '{"title":"A Codex title"}' > "$1"
    fi
    shift
done
cat > "$TTL1_TEST_DIR/stdin"
"#,
    );
    let answer = cli
        .run("codex", &ModelSelection::new("gpt-6-luna"), &[], TIMEOUT)
        .await
        .unwrap();
    assert_eq!(answer["title"], "A Codex title");
    let args = cli.read("args");
    for flag in [
        "exec",
        "--ephemeral",
        "--sandbox\nread-only",
        "--thread-source\nthread_title",
        "model_reasoning_effort=\"low\"",
        "mcp_servers={\"example.dev\"={enabled=false}}",
        "features.hooks=false",
        "features.plugins=false",
    ] {
        assert!(args.contains(flag), "{args}");
    }
    assert!(!args.contains("A private prompt"));
    assert_eq!(cli.read("stdin"), "A private prompt");
}

#[tokio::test]
async fn antigravity_uses_a_disposable_session_and_refuses_tools() {
    let script = |prompt: &str| {
        format!(
            r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$TTL1_TEST_DIR/requests"
    case "$line" in
      *'"method":"initialize"'*) echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}' ;;
      *'"method":"session/new"'*) echo '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"ephemeral"}}}}' ;;
      *'"method":"session/prompt"'*) {prompt} ;;
    esac
done
"#
        )
    };
    let good = Cli::new(&script(
        r#"
echo '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"{\"title\":\"An agy title\"}"}}}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
"#,
    ));
    let model = ModelSelection::new("antigravity-default");
    assert_eq!(
        good.run("antigravity", &model, &[], TIMEOUT).await.unwrap()["title"],
        "An agy title"
    );
    assert!(!good.read("requests").contains("session/set_"));
    assert!(good.read("requests").contains("Use no tools"));
    let bad = Cli::new(&script(
        r#"echo '{"jsonrpc":"2.0","id":"read","method":"fs/read_text_file","params":{"path":"forbidden"}}'"#,
    ));
    assert!(
        bad.run("antigravity", &model, &[], TIMEOUT)
            .await
            .unwrap_err()
            .contains("requested a tool")
    );
    std::fs::create_dir(good.dir.path().join("config")).unwrap();
    std::fs::write(
        good.dir.path().join("config/hooks.json"),
        r#"{"hooks":{"beforeTool":[{}]}}"#,
    )
    .unwrap();
    assert!(!antigravity_available(&good.config));
}

#[tokio::test]
async fn cli_errors_invalid_output_and_timeouts_are_reported() {
    let model = ModelSelection::new("haiku");
    for (script, message) in [
        (
            "cat >/dev/null; echo '401 Unauthorized' >&2; exit 1",
            "401 Unauthorized",
        ),
        ("cat >/dev/null; echo 'not JSON'", "no result"),
        ("cat >/dev/null; exec sleep 30", "timed out"),
    ] {
        let cli = Cli::new(script);
        let timeout = if message == "timed out" {
            Duration::from_millis(100)
        } else {
            TIMEOUT
        };
        let actual = cli
            .run("claudeAgent", &model, &[], timeout)
            .await
            .unwrap_err();
        assert!(actual.contains(message), "{actual}");
    }
}

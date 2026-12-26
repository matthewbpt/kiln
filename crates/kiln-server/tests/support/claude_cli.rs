//! Terminal threads over a real server, with `stand-in-claude` in place of Claude Code's CLI. The
//! provider instances are real ones from the settings, so their program, environment and
//! arguments reach the CLI as they do for a user.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiln_protocol::terminal::AGENT_TERMINAL_ID;
use kiln_server::ServerOptions;
use kiln_server::providers::{DriverSpec, ProviderSetup};
use serde_json::{Value, json};

use super::fake_provider::FakeProvider;
use super::{Harness, Rpc, init_repo};

const DEADLINE: Duration = Duration::from_secs(20);

/// A server whose Claude is the stand-in, with one project (`project-1`) in a git repository.
pub struct ClaudeCli {
    pub harness: Harness,
    pub machine: Machine,
}

/// What is there whether or not a server runs.
pub struct Machine {
    pub repo: tempfile::TempDir,
    /// The instance's `CLAUDE_CONFIG_DIR`.
    pub config: tempfile::TempDir,
    launches: tempfile::TempDir,
}

impl std::ops::Deref for ClaudeCli {
    type Target = Machine;

    fn deref(&self) -> &Machine {
        &self.machine
    }
}

/// A permission request whose hook the CLI waits on.
pub struct Asked(PathBuf);

impl Asked {
    fn status(&self) -> Option<u16> {
        let status = std::fs::read_to_string(self.0.with_extension("status")).ok()?;
        status.parse().ok()
    }

    pub fn waits(&self) -> bool {
        self.status().is_none()
    }

    /// The hook's answer, once it is in: its status (0: the connection was lost) and its body.
    pub async fn answer(&self) -> (u16, Value) {
        let started = Instant::now();
        loop {
            if let Some(status) = self.status() {
                let body = std::fs::read(self.0.with_extension("answer")).unwrap_or_default();
                return (status, serde_json::from_slice(&body).unwrap_or_default());
            }
            assert!(started.elapsed() < DEADLINE, "the hook was never answered");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// The CLI stops waiting for the hook, as after Esc at its prompt.
    pub fn hang_up(&self) {
        let pid = std::fs::read_to_string(self.0.with_extension("pid")).unwrap();
        let status = std::process::Command::new("kill").arg(pid.trim()).status();
        assert!(status.unwrap().success());
    }
}

/// One launch of the CLI.
pub struct Launch {
    dir: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub pid: u32,
}

impl ClaudeCli {
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// [`Self::start`], with `tweak` applied to the options. A fake Codex is there too.
    pub async fn start_with(tweak: impl FnOnce(&mut ServerOptions)) -> Self {
        let launches = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.json"),
            json!({"providerInstances": {
                "claudeAgent": instance(launches.path(), config.path(), "first", ""),
                "claude-work": instance(launches.path(), config.path(), "work", "--chrome"),
            }})
            .to_string(),
        )
        .unwrap();
        let harness = Self::serve(home, tweak).await;
        let repo = init_repo();
        harness
            .rpc()
            .await
            .ok(
                "projects.mutate",
                json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
                       "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
            )
            .await;
        ClaudeCli {
            harness,
            machine: Machine {
                repo,
                config,
                launches,
            },
        }
    }

    async fn serve(home: tempfile::TempDir, tweak: impl FnOnce(&mut ServerOptions)) -> Harness {
        let mut options = super::options(home.path());
        options.providers = ProviderSetup::Drivers(vec![
            DriverSpec {
                driver: Arc::new(kiln_providers::claude::ClaudeDriver),
                display_name: "Claude".into(),
                default_binary: concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/support/stand-in-claude"
                )
                .into(),
                models: FakeProvider::models(),
                locate: false,
            },
            FakeProvider::new().driver_spec("codex"),
        ]);
        tweak(&mut options);
        let app = kiln_server::App::open(options).unwrap();
        let registry = app.default_registry();
        let server = app.serve(registry).await.unwrap();
        Harness {
            home,
            base: format!("http://{}", server.local_addr()),
            server,
            http: reqwest::Client::new(),
        }
    }

    /// Stops the server and starts it again on the same home.
    pub async fn restart(self) -> Self {
        let (home, machine) = self.stop().await;
        Self::again(home, machine, |_| {}).await
    }

    pub async fn stop(self) -> (tempfile::TempDir, Machine) {
        (self.harness.stop().await, self.machine)
    }

    /// Serves a home that an earlier one had.
    pub async fn again(
        home: tempfile::TempDir,
        machine: Machine,
        tweak: impl FnOnce(&mut ServerOptions),
    ) -> Self {
        let harness = Self::serve(home, tweak).await;
        ClaudeCli { harness, machine }
    }

    /// Creates a Terminal thread with `extra` over a plain launch, and returns the answer.
    pub async fn create(&self, rpc: &mut Rpc, command_id: &str, extra: Value) -> Value {
        rpc.ok(
            "kiln.terminalThreads.launch",
            launch_input(command_id, extra),
        )
        .await
    }

    /// Attaches to the thread's CLI and returns the stream with its snapshot.
    pub async fn attach(&self, rpc: &mut Rpc, thread_id: &str) -> (u64, Value) {
        let stream = rpc
            .subscribe(
                "terminal.attach",
                json!({"threadId": thread_id, "terminalId": AGENT_TERMINAL_ID,
                       "cwd": "/", "restartIfNotRunning": true}),
            )
            .await;
        let snapshot = rpc.next(stream).await["snapshot"].clone();
        (stream, snapshot)
    }
}

impl Machine {
    fn launched(&self) -> Vec<Launch> {
        (1..)
            .map(|n: u32| self.launches.path().join(n.to_string()))
            .take_while(|dir| dir.exists())
            .filter(|dir| dir.join("ready").exists())
            .map(Launch::read)
            .collect()
    }

    /// The interactive launches that are up so far. One made earlier may still be missing.
    pub fn launches(&self) -> Vec<Launch> {
        let mut launched = self.launched();
        launched.retain(|launch| !launch.structured());
        launched
    }

    /// The structured sessions opened so far; the server's probes persist none.
    pub fn sessions(&self) -> usize {
        self.launched()
            .iter()
            .filter(|launch| launch.structured() && !launch.has("--no-session-persistence"))
            .count()
    }

    /// The `n`th interactive launch (from 1), once it is running. Of several made at the same time,
    /// await the last first: then all are up, and each has its number.
    pub async fn launch(&self, n: usize) -> Launch {
        let started = Instant::now();
        loop {
            if let Some(launch) = self.launches().into_iter().nth(n - 1) {
                return launch;
            }
            assert!(started.elapsed() < DEADLINE, "launch {n} never came");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Has Claude keep a transcript of the session, as it does from the first prompt on.
    pub fn save_session(&self, session_id: &str) {
        let project = self.config.path().join("projects").join("-work-repo");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{session_id}.jsonl")), "{}\n").unwrap();
    }
}

fn instance(launches: &Path, config: &Path, account: &str, args: &str) -> Value {
    let variable =
        |name: &str, value: &str| json!({"name": name, "value": value, "sensitive": false});
    json!({"driver": "claudeAgent", "enabled": true,
           "environment": [
               variable("KILN_STAND_IN", &launches.display().to_string()),
               variable("KILN_TEST_ACCOUNT", account),
           ],
           "config": {"homePath": config.display().to_string(), "launchArgs": args}})
}

pub fn launch_input(command_id: &str, extra: Value) -> Value {
    let mut input = json!({
        "commandId": command_id, "projectId": "project-1", "title": "In the terminal",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
        "runtimeMode": "approval-required", "interactionMode": "default",
        "workspaceStrategy": {"type": "root"},
    });
    input
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    input
}

impl Launch {
    fn read(dir: PathBuf) -> Launch {
        let text = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        Launch {
            args: text("args")
                .split_terminator('\0')
                .map(str::to_owned)
                .collect(),
            env: text("env")
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            cwd: text("cwd").trim_end().into(),
            pid: text("ready").trim().parse().unwrap(),
            dir,
        }
    }

    fn structured(&self) -> bool {
        self.has("stream-json")
    }

    pub fn has(&self, argument: &str) -> bool {
        self.args.iter().any(|given| given == argument)
    }

    /// The argument after `flag`.
    pub fn option(&self, flag: &str) -> Option<&str> {
        let at = self.args.iter().position(|given| given == flag)?;
        self.args.get(at + 1).map(String::as_str)
    }

    pub fn var(&self, name: &str) -> Option<&str> {
        let (_, value) = self.env.iter().find(|(given, _)| given == name)?;
        Some(value)
    }

    /// What the file passed with `flag` held, and the modes of its folder and of the file.
    pub fn private_file(&self, flag: &str) -> (String, Vec<String>) {
        let read = |kind: &str| std::fs::read_to_string(self.dir.join(format!("{kind}{flag}")));
        let modes = read("mode").unwrap().lines().map(str::to_owned).collect();
        (read("file").unwrap(), modes)
    }

    /// The hooks the CLI was given for `event`, as it reads them: the settings' own shape.
    pub fn hooks(&self, event: &str) -> Vec<Value> {
        let (settings, _) = self.private_file("--settings");
        let settings: Value = serde_json::from_str(&settings).unwrap();
        settings["hooks"][event]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["hooks"].as_array().unwrap().clone())
            .collect()
    }

    /// Has the CLI pass `payload` on as Claude Code does, to the hooks set for its event: it runs
    /// their commands, and posts to the others, giving up after their timeout. Returns the
    /// statuses of the answers (0: none came) once they are in.
    pub async fn hook(&self, payload: &Value) -> Vec<u16> {
        let event = payload["hook_event_name"].as_str().unwrap();
        let mut statuses = Vec::new();
        for hook in self.hooks(event) {
            if hook["type"] == "http" {
                let token = hook["headers"]["Authorization"].as_str().unwrap();
                statuses.push(self.post(&hook, Some(token), &payload.to_string()).await);
            } else {
                let file = self.dir.join("stdin").display().to_string();
                std::fs::write(&file, payload.to_string()).unwrap();
                let command = hook["command"].as_str().unwrap();
                let step = self.tell(&format!("( {command} ) < '{file}'"));
                self.finished(step).await;
            }
        }
        statuses
    }

    /// Posts `body` to a hook's address with this `Authorization`.
    pub async fn post(&self, hook: &Value, authorization: Option<&str>, body: &str) -> u16 {
        let file = |kind: &str| self.dir.join(kind).display().to_string();
        std::fs::write(file("body"), body).unwrap();
        let header = authorization.map(|value| format!("Authorization: {value}"));
        std::fs::write(file("header"), header.unwrap_or_default()).unwrap();
        let step = self.tell(&format!(
            "curl -s -o /dev/null -w '%{{http_code}}' --max-time {} -H @'{}' \
             -H 'Content-Type: application/json' --data-binary @'{}' {} > '{}'",
            hook["timeout"],
            file("header"),
            file("body"),
            hook["url"].as_str().unwrap(),
            file("status"),
        ));
        self.finished(step).await;
        let status = std::fs::read_to_string(file("status")).unwrap();
        if status.is_empty() {
            // curl always writes one, unless it is killed: the CLI was closed while it waited, and
            // the shell got this far before it went too. To a test that is still no answer.
            tokio::time::sleep(DEADLINE).await;
            panic!("the CLI was closed while it waited for a hook");
        }
        status.parse().unwrap()
    }

    /// Has the CLI post a permission request and go on, as Claude Code does: its own prompt shows
    /// at the same time. An answer to the hook may still come.
    pub async fn ask(&self, payload: &Value) -> Asked {
        let hooks = self.hooks(payload["hook_event_name"].as_str().unwrap());
        let [hook] = &hooks[..] else {
            panic!("one hook, not {hooks:?}");
        };
        let asked = Asked(self.dir.join(format!("ask-{}", uuid::Uuid::new_v4())));
        let token = hook["headers"]["Authorization"].as_str().unwrap();
        std::fs::write(asked.0.with_extension("body"), payload.to_string()).unwrap();
        let header = format!("Authorization: {token}");
        std::fs::write(asked.0.with_extension("header"), header).unwrap();
        let file = asked.0.display();
        let step = self.tell(&format!(
            "curl -s -o '{file}.answer' -w '%{{http_code}}' --max-time {} -H @'{file}.header' \
             -H 'Content-Type: application/json' --data-binary @'{file}.body' {} > '{file}.status' &\n\
             echo $! > '{file}.pid'",
            hook["timeout"],
            hook["url"].as_str().unwrap(),
        ));
        self.finished(step).await;
        asked
    }

    /// Waits for a snippet given with [`Self::tell`] to have run.
    pub async fn finished(&self, step: u32) {
        let done = self.dir.join("do").join(format!("{step}.done"));
        let started = Instant::now();
        while !done.exists() {
            assert!(
                started.elapsed() < DEADLINE,
                "the CLI did not get to {step}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Has the CLI run a shell snippet, after the ones it was given before. Returns its number.
    pub fn tell(&self, snippet: &str) -> u32 {
        let steps = self.dir.join("do");
        let n = (1..)
            .find(|n: &u32| !steps.join(n.to_string()).exists())
            .unwrap();
        let draft = self.dir.join("draft");
        std::fs::write(&draft, format!("{snippet}\n")).unwrap();
        std::fs::rename(draft, steps.join(n.to_string())).unwrap();
        n
    }

    /// What is typed in the terminal next, or nothing if that takes longer than `tenths` of a
    /// second.
    pub async fn typed(&self, tenths: u8) -> String {
        let keys = self.dir.join("typed").display().to_string();
        let step = self.tell(&format!(
            "stty raw -echo min 0 time {tenths}; dd bs=64 count=1 2>/dev/null > '{keys}'"
        ));
        self.finished(step).await;
        std::fs::read_to_string(keys).unwrap()
    }

    pub fn alive(&self) -> bool {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &self.pid.to_string()])
            .output()
            .unwrap()
            .stdout;
        state.first().is_some_and(|state| *state != b'Z')
    }

    pub async fn gone(&self) {
        let started = Instant::now();
        while self.alive() {
            assert!(started.elapsed() < DEADLINE, "the CLI still runs");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

//! Terminal threads of Codex over a real server, with `stand-in-codex` in place of the binary. It
//! runs as processes of their own: the app-server, which Kiln starts, and the CLI in the thread's
//! terminal, which attaches to it and does what is typed (`codex_stand_in.rs` of
//! kiln-providers' tests).
//!
//! The test binary has to have a test `stand_in_codex` that runs it, as `terminal_codex.rs` does.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiln_providers::codex::CodexDriver;
use kiln_server::ServerOptions;
use kiln_server::providers::{DriverSpec, ProviderSetup};
use serde_json::{Value, json};

use super::claude_cli::launch_input;
use super::fake_provider::FakeProvider;
use super::{Harness, Rpc, init_repo};

const STAND_IN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/stand-in-codex");
const DEADLINE: Duration = Duration::from_secs(20);

/// A server whose Codex is the stand-in, with one project (`project-1`) in a git repository.
pub struct CodexCli {
    pub harness: Harness,
    pub machine: Machine,
}

/// What is there whether or not a server runs.
pub struct Machine {
    pub repo: tempfile::TempDir,
    codex: tempfile::TempDir,
}

impl Machine {
    /// Codex is uninstalled. What runs goes on.
    pub fn uninstall(&self) {
        std::fs::remove_file(self.codex.path().join("codex")).unwrap();
    }

    /// Where Codex keeps the conversation, which exists from its first turn on.
    pub fn rollout(&self, native_id: &str) -> PathBuf {
        self.codex.path().join("home/threads").join(native_id)
    }
}

/// One launch of the CLI.
pub struct Launch {
    pub args: Vec<String>,
    pub pid: u32,
}

fn instance(codex: &std::path::Path, old: bool) -> Value {
    let variable =
        |name: &str, value: &str| json!({"name": name, "value": value, "sensitive": false});
    let folder = |name: &str| codex.join(name).display().to_string();
    let exe = std::env::current_exe().unwrap().display().to_string();
    let mut environment = vec![
        variable("KILN_STAND_IN", &folder("launches")),
        variable("KILN_STAND_IN_EXE", &exe),
        variable("CODEX_HOME", &folder("home")),
    ];
    if old {
        environment.push(variable("KILN_STAND_IN_OLD", "1"));
    }
    json!({"driver": "codex", "enabled": true, "environment": environment,
           "config": {"binaryPath": folder("codex")}})
}

impl CodexCli {
    pub async fn start() -> Self {
        Self::start_with(false, |_| {}).await
    }

    /// With the machine's own `codex`, in this home.
    pub async fn real(codex_home: &str) -> Self {
        let environment = json!([{"name": "CODEX_HOME", "value": codex_home, "sensitive": false}]);
        let instance = json!({"driver": "codex", "enabled": true, "environment": environment,
                              "config": {"binaryPath": "codex"}});
        let codex = tempfile::tempdir().unwrap();
        Self::open(codex, json!({"codex": instance}), |_| {}).await
    }

    /// `also_old`: there is a second instance, `codex-old`, whose Codex doesn't know `--listen`.
    pub async fn start_with(also_old: bool, tweak: impl FnOnce(&mut ServerOptions)) -> Self {
        let codex = tempfile::tempdir().unwrap();
        for folder in ["launches", "home"] {
            std::fs::create_dir(codex.path().join(folder)).unwrap();
        }
        // A link, as macOS takes seconds to vet a new script.
        std::os::unix::fs::symlink(STAND_IN, codex.path().join("codex")).unwrap();
        let mut instances = json!({"codex": instance(codex.path(), false)});
        if also_old {
            instances["codex-old"] = instance(codex.path(), true);
        }
        Self::open(codex, instances, tweak).await
    }

    async fn open(
        codex: tempfile::TempDir,
        instances: Value,
        tweak: impl FnOnce(&mut ServerOptions),
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let settings = json!({"providerInstances": instances});
        std::fs::write(home.path().join("settings.json"), settings.to_string()).unwrap();
        let harness = Self::serve(home, tweak).await;
        let repo = init_repo();
        let project = json!({
            "type": "project.create", "commandId": "p", "projectId": "project-1",
            "title": "Demo", "workspaceRoot": repo.path().display().to_string(),
        });
        harness.rpc().await.ok("projects.mutate", project).await;
        CodexCli {
            harness,
            machine: Machine { repo, codex },
        }
    }

    async fn serve(home: tempfile::TempDir, tweak: impl FnOnce(&mut ServerOptions)) -> Harness {
        let mut options = super::options(home.path());
        options.providers = ProviderSetup::Drivers(vec![DriverSpec {
            driver: Arc::new(CodexDriver),
            display_name: "Codex".into(),
            default_binary: STAND_IN.into(),
            models: FakeProvider::models(),
            locate: false,
        }]);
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
        let home = self.harness.stop().await;
        CodexCli {
            harness: Self::serve(home, |_| {}).await,
            machine: self.machine,
        }
    }

    /// Where Terminal threads are possible, once Codex is among the drivers.
    pub async fn offered(&self, rpc: &mut Rpc) -> Value {
        let started = Instant::now();
        loop {
            let config = rpc.ok("server.getConfig", json!({})).await;
            let support = &config["environment"]["capabilities"]["kilnTerminalThreads"];
            let drivers = support["drivers"].as_array().unwrap();
            if drivers.iter().any(|driver| driver == "codex") {
                return support.clone();
            }
            assert!(started.elapsed() < DEADLINE, "never offered: {support}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Creates a Terminal thread with `extra` over a plain launch, and returns its id.
    pub async fn create(&self, rpc: &mut Rpc, command_id: &str, extra: Value) -> String {
        self.offered(rpc).await;
        let mut input = launch_input(
            command_id,
            json!({"modelSelection": {"instanceId": "codex", "model": "gpt-6-luna"}}),
        );
        let fields = input.as_object_mut().unwrap();
        fields.extend(extra.as_object().unwrap().clone());
        let launched = rpc.ok("kiln.terminalThreads.launch", input).await;
        assert_eq!(launched.get("startError"), None, "{launched}");
        launched["threadId"].as_str().unwrap().into()
    }

    /// The launches of the CLI so far; the app-server's aren't among them.
    pub fn launches(&self) -> Vec<Launch> {
        let folder = self.machine.codex.path().join("launches");
        (1..)
            .map(|n: u32| folder.join(n.to_string()))
            .take_while(|dir| dir.exists())
            .filter_map(|dir| {
                let args = std::fs::read_to_string(dir.join("args")).ok()?;
                let pid = std::fs::read_to_string(dir.join("pid")).ok()?;
                Some(Launch {
                    args: args.split_terminator('\0').map(str::to_owned).collect(),
                    pid: pid.trim().parse().unwrap(),
                })
            })
            .filter(|launch| launch.args[0] == "resume")
            .collect()
    }

    /// The `n`th launch of the CLI (from 1).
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
}

//! Scheduled tasks on a REAL T3 server through the app's own backend, with this computer's Kiln
//! connected beside it. Ignored by default: it needs `~/.t3/bin/t3` (override with `T3_CLI`).
//! Only the child this test spawns is ever killed. No model is asked: the task is saved paused,
//! and is run only once its project is one that does not exist.
//!
//! `cargo test -p kiln-app --test real_t3_scheduled_tasks -- --ignored --nocapture`

#[path = "support/separate.rs"]
mod separate;

use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::time::Duration;

use kiln_app::backend::Backend as _;
use kiln_app::launch::{LaunchOptions, launch};
use kiln_app::model::*;
use separate::within;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

struct RealT3 {
    child: Child,
    base_dir: tempfile::TempDir,
    cli: PathBuf,
    port: u16,
}

impl RealT3 {
    fn start(cli: PathBuf) -> Self {
        let base_dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = std::process::Command::new(&cli)
            .args(["serve", "--base-dir"])
            .arg(base_dir.path())
            .args(["--port", &port.to_string(), "--no-browser"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning the reference t3 server");
        RealT3 {
            child,
            base_dir,
            cli,
            port,
        }
    }

    /// A pairing code, once the server is far enough up to make one.
    async fn pairing_code(&self) -> String {
        within("a pairing code from the t3 CLI", async {
            loop {
                if let Some(code) = self
                    .ready()
                    .await
                    .then(|| self.make_pairing_code())
                    .flatten()
                {
                    return code;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await
    }

    /// Whether it answers with its descriptor: while starting it listens, and answers 503.
    async fn ready(&self) -> bool {
        let answer = async {
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await?;
            let request = "GET /.well-known/t3/environment HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
            socket.write_all(request.as_bytes()).await?;
            let mut answer = Vec::new();
            socket.read_to_end(&mut answer).await?;
            std::io::Result::Ok(answer)
        };
        answer
            .await
            .is_ok_and(|answer| answer.starts_with(b"HTTP/1.1 200"))
    }

    fn make_pairing_code(&self) -> Option<String> {
        let output = std::process::Command::new(&self.cli)
            .args(["auth", "pairing", "create", "--json", "--base-dir"])
            .arg(self.base_dir.path())
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        Some(body["credential"].as_str()?.to_owned())
    }
}

impl Drop for RealT3 {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The app's state, fed by its backend as the window feeds it.
struct App {
    backend: std::sync::Arc<kiln_app::client::ClientBackend>,
    updates: async_channel::Receiver<Update>,
    state: AppState,
}

impl App {
    async fn until<T>(&mut self, what: &str, mut found: impl FnMut(&AppState) -> Option<T>) -> T {
        within(what, async {
            loop {
                if let Some(found) = found(&self.state) {
                    return found;
                }
                let update = self.updates.recv().await.expect("backend closed");
                if let Update::ScheduledTaskActionDone { result, .. } = &update {
                    assert_eq!(result, &Ok(()), "while waiting for {what}");
                }
                if let Update::AddEnvironmentFinished { error: Some(error) } = &update {
                    panic!("pairing failed while waiting for {what}: {error}");
                }
                self.state.apply(update);
            }
        })
        .await
    }
}

fn environment(state: &AppState, label: &str) -> Option<Environment> {
    state
        .connected_environments()
        .into_iter()
        .find(|e| e.label == label)
        .cloned()
}

#[tokio::test]
#[ignore = "needs the local t3 install (~/.t3/bin/t3)"]
async fn a_task_is_created_and_managed_on_a_real_t3_server() {
    let cli = std::env::var_os("T3_CLI")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".t3/bin/t3")))
        .filter(|path| path.exists());
    let Some(cli) = cli else {
        eprintln!("skipping: no t3 CLI at ~/.t3/bin/t3 (set T3_CLI)");
        return;
    };
    let t3 = RealT3::start(cli);
    let home = tempfile::tempdir().unwrap();
    separate::without_providers(home.path());
    let mut options = LaunchOptions::new(home.path().to_path_buf(), Some(separate::server(true)));
    options.port = 0;
    let launched = launch(tokio::runtime::Handle::current(), options)
        .await
        .unwrap();
    let mut app = App {
        updates: launched.backend.subscribe(),
        backend: launched.backend.clone(),
        state: AppState::default(),
    };
    let local = app
        .until("this computer", |s| environment(s, "Local"))
        .await;
    app.backend.execute(Command::AddEnvironment {
        target: format!("127.0.0.1:{}", t3.port),
        code: Some(t3.pairing_code().await),
    });
    let real = app
        .until("the real server", |s| {
            s.connected_environments()
                .into_iter()
                .find(|e| e.kind == EnvironmentKind::Remote)
                .cloned()
        })
        .await;
    let full = TaskSupport {
        once: true,
        thread_modes: true,
    };
    assert_eq!(real.scheduled_tasks, full, "a real T3 server");
    assert_eq!(local.scheduled_tasks, full, "our server");
    app.until("this app's scopes there", |s| {
        s.environment_access(real.id.as_str())?.can_operate()
    })
    .await;
    assert_eq!(app.state.tasks_denied(&real.id), None);

    // Its project, made as the app makes one.
    let folder = tempfile::tempdir().unwrap();
    app.backend.execute(Command::CreateProject {
        environment_id: real.id.clone(),
        project_id: ProjectId::new("project-tasks"),
        title: "Tasks".into(),
        workspace_root: folder.path().display().to_string(),
    });
    app.until("its project", |s| {
        s.task_projects(&real.id).first().map(|_| ())
    })
    .await;

    // The form's draft, started here and moved there. Paused, so nothing runs it.
    let now = chrono::Utc::now();
    let mut draft = TaskDraft::new(local.id.clone(), now);
    draft.title = "Triage".into();
    draft.prompt = "Sort the issues.".into();
    draft.kind = ScheduleKind::Once;
    draft.enabled = false;
    draft.move_to(real.id.clone());
    // CI-like machines have no signed-in provider: then the model is named by hand.
    let input = match app.state.task_input(&draft, now) {
        Ok(input) => input,
        Err(_) => {
            draft.model = Some(ModelSelection::new(ProviderKind::ClaudeAgent, "haiku"));
            draft.project_id = app.state.task_project(&draft);
            draft.to_upsert(now).unwrap()
        }
    };
    assert_eq!(input["projectId"], "project-tasks");
    app.backend.execute(Command::SaveScheduledTask {
        environment_id: real.id.clone(),
        request: 1,
        input,
    });
    let task = app
        .until("the task there", |s| {
            s.scheduled_tasks().of(&real.id)?.tasks.first().cloned()
        })
        .await;
    assert_eq!((task.title.as_str(), task.enabled), ("Triage", false));
    let here = |s: &AppState| {
        s.scheduled_tasks()
            .of(&local.id)
            .map_or(0, |t| t.tasks.len())
    };
    assert_eq!(here(&app.state), 0, "only there");

    // Edit: a schedule far off, on a project that does not exist, so its run fails at launch.
    let mut edit = TaskDraft::edit(real.id.clone(), &task);
    edit.title = "Renamed".into();
    edit.kind = ScheduleKind::Interval;
    edit.interval_minutes = "600".into();
    edit.project_id = Some(ProjectId::new("no-such-project"));
    let input = app.state.task_input(&edit, now).unwrap();
    app.backend.execute(Command::SaveScheduledTask {
        environment_id: real.id.clone(),
        request: 1,
        input,
    });
    let current = |s: &AppState| s.scheduled_tasks().task(&real.id, &task.id).cloned();
    app.until("the edit", |s| current(s).filter(|t| t.title == "Renamed"))
        .await;

    for enabled in [true, false] {
        app.backend.execute(Command::SetScheduledTaskEnabled {
            environment_id: real.id.clone(),
            id: task.id.clone(),
            enabled,
        });
        app.until("resume, then pause", |s| {
            current(s).filter(|t| t.enabled == enabled)
        })
        .await;
    }
    app.backend.execute(Command::RunScheduledTask {
        environment_id: real.id.clone(),
        id: task.id.clone(),
    });
    app.until("the run", |s| {
        current(s).filter(|t| t.last_run == LastRun::Failed)
    })
    .await;
    app.backend.execute(Command::DeleteScheduledTask {
        environment_id: real.id.clone(),
        id: task.id.clone(),
    });
    app.until("the delete", |s| current(s).is_none().then_some(()))
        .await;
    assert_eq!(here(&app.state), 0);
}

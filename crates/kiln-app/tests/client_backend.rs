//! `ClientBackend` against real servers: this computer's own, "Local", then a second
//! server added through the dialog's command and removed again.

#[path = "support/separate.rs"]
mod separate;

use std::sync::Arc;
use std::time::Duration;

use kiln_app::backend::Backend as _;
use kiln_app::client::ClientBackend;
use kiln_app::launch::{LaunchOptions, launch};
use kiln_app::model::*;
use kiln_client::connection::WsConnector;
use kiln_client::credentials::FileCredentialStore;
use kiln_client::pairing::{ClientIdentity, PairingTarget};
use kiln_client::registry::EnvironmentRegistry;
use kiln_client::supervisor::BackoffPolicy;
use kiln_protocol::auth::AuthScope;
use kiln_server::auth::{PairingOptions, issue_pairing_credential};
use kiln_server::{App, RunningServer, ServerOptions};
use separate::within;

/// Tests never take the app's real port: each server listens on a free one. It stops with the app.
fn local_options(home: &std::path::Path) -> LaunchOptions {
    let mut options = LaunchOptions::new(home.to_path_buf(), Some(separate::server(true)));
    options.port = 0;
    options
}

/// Settings that point Claude and Codex at a program that exits at once: threads can be made for
/// them on a machine without their CLIs, and a run never reaches a real one.
fn stub_providers(home: &std::path::Path) {
    let stub = |driver: &str| serde_json::json!({"driver": driver, "config": {"binaryPath": "/usr/bin/false"}});
    let settings = serde_json::json!({
        "providerInstances": {"claudeAgent": stub("claudeAgent"), "codex": stub("codex")}
    });
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();
}

/// Reads updates until `pick` accepts one.
async fn next<T>(
    rx: &async_channel::Receiver<Update>,
    mut pick: impl FnMut(&Update) -> Option<T>,
) -> T {
    let wait = async {
        loop {
            let update = rx.recv().await.expect("backend closed");
            if let Some(found) = pick(&update) {
                return found;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("timed out waiting for an update")
}

fn connected(update: &Update, label: &str) -> Option<Environment> {
    match update {
        Update::EnvironmentUpserted(env)
            if env.label == label && env.connection == ConnectionState::Connected =>
        {
            Some(env.clone())
        }
        _ => None,
    }
}

fn observed_project<'a>(update: &'a Update, id: &ProjectId) -> Option<&'a Project> {
    match update {
        Update::ProjectUpserted(project) if &project.id == id => Some(project),
        Update::InitialProjects { projects, .. } => projects.iter().find(|p| &p.id == id),
        Update::Snapshot(snapshot) => snapshot.projects.iter().find(|p| &p.id == id),
        _ => None,
    }
}

#[tokio::test]
async fn the_apps_server_pairs_automatically_and_appears_as_local_then_remotes_come_and_go() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));

    let local = next(&rx, |u| connected(u, "Local")).await;
    assert_eq!(local.kind, EnvironmentKind::Local);

    // A second server, added the way the dialog does: host + pairing code.
    let remote_home = tempfile::tempdir().unwrap();
    let mut options = ServerOptions::new(remote_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.label = Some("Build box".into());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let remote = app.serve(registry).await.unwrap();
    let code = issue_pairing_credential(remote_home.path(), PairingOptions::default())
        .unwrap()
        .credential;

    launched.backend.execute(Command::AddEnvironment {
        target: remote.local_addr().to_string(),
        code: Some(code),
    });
    next(&rx, |u| match u {
        Update::AddEnvironmentFinished { error: None } => Some(()),
        Update::AddEnvironmentFinished { error: Some(e) } => panic!("pairing failed: {e}"),
        _ => None,
    })
    .await;
    let added = next(&rx, |u| connected(u, "Build box")).await;
    assert_eq!(added.kind, EnvironmentKind::Remote);

    // It is saved: a fresh launch on the same home reconnects without pairing again.
    let saved = std::fs::read_dir(home.path().join("environments"))
        .unwrap()
        .count();
    assert_eq!(
        saved, 2,
        "the remote and Local (kept so its session is reused)"
    );

    launched.backend.execute(Command::RemoveEnvironment {
        environment_id: added.id.clone(),
    });
    next(&rx, |u| match u {
        Update::EnvironmentRemoved(id) if *id == added.id => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        std::fs::read_dir(home.path().join("environments"))
            .unwrap()
            .count(),
        1,
        "Local stays"
    );

    // The local environment cannot be removed from the UI.
    launched.backend.execute(Command::RemoveEnvironment {
        environment_id: local.id.clone(),
    });

    remote.shutdown().await;
    launched.shutdown().await;
}

/// Both are read once, soon after connecting: a window that subscribes later must still get them.
#[tokio::test]
async fn a_late_subscriber_receives_scheduled_tasks_and_access_requests() {
    async fn both(rx: &async_channel::Receiver<Update>, who: &str) {
        let (mut tasks_loaded, mut access_requests) = (false, false);
        let wait = async {
            while !(tasks_loaded && access_requests) {
                match rx.recv().await.expect("backend closed") {
                    Update::ScheduledTasksChanged { tasks, .. } => tasks_loaded |= tasks.loaded,
                    Update::AccessRequestsChanged(_) => access_requests = true,
                    _ => {}
                }
            }
        };
        let finished = tokio::time::timeout(Duration::from_secs(20), wait).await;
        assert!(
            finished.is_ok(),
            "{who} subscriber: scheduled tasks loaded: {tasks_loaded}, \
             access requests: {access_requests}"
        );
    }

    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    both(&launched.backend.subscribe(), "first").await;

    let late = launched.backend.subscribe();
    assert!(matches!(late.recv().await.unwrap(), Update::Snapshot(_)));
    both(&late, "late").await;

    launched.shutdown().await;
}

fn refresh_ended(update: &Update) -> Option<Result<(), String>> {
    match update {
        Update::ProvidersRefreshed(result) => Some(result.clone()),
        _ => None,
    }
}

/// A backend paired with a real server, named as this computer's own. The homes live as long as
/// it does.
struct PairedBackend {
    server: RunningServer,
    registry: Arc<EnvironmentRegistry>,
    backend: ClientBackend,
    environment_id: String,
    _homes: (tempfile::TempDir, tempfile::TempDir),
}

/// Paired with `scopes`, or with a pairing's usual ones.
async fn paired_backend(scopes: Option<Vec<AuthScope>>) -> PairedBackend {
    let server_home = tempfile::tempdir().unwrap();
    stub_providers(server_home.path());
    let mut options = ServerOptions::new(server_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    let app = App::open(options).unwrap();
    let providers = app.default_registry();
    let server = within("starting the server", app.serve(providers))
        .await
        .unwrap();
    let code = issue_pairing_credential(
        server_home.path(),
        PairingOptions {
            scopes,
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;

    let client_home = tempfile::tempdir().unwrap();
    let registry = Arc::new(EnvironmentRegistry::new(
        Arc::new(FileCredentialStore::new(client_home.path().to_path_buf())),
        Arc::new(WsConnector::default()),
        BackoffPolicy::default(),
    ));
    let target =
        PairingTarget::from_host_and_code(&server.local_addr().to_string(), &code).unwrap();
    let paired = registry
        .pair(&target, &ClientIdentity::default())
        .await
        .unwrap();
    let environment_id = paired.record().environment_id;
    let backend = ClientBackend::new(
        tokio::runtime::Handle::current(),
        registry.clone(),
        Some(environment_id.clone()),
    );
    PairedBackend {
        server,
        registry,
        backend,
        environment_id,
        _homes: (server_home, client_home),
    }
}

/// The environment that this update, or the first snapshot, says is connected.
fn connected_in(update: &Update) -> Option<Environment> {
    let is_connected = |e: &&Environment| e.connection == ConnectionState::Connected;
    match update {
        Update::Snapshot(snapshot) => snapshot.environments.iter().find(is_connected).cloned(),
        Update::EnvironmentUpserted(e) => Some(e).filter(is_connected).cloned(),
        _ => None,
    }
}

/// A read of a pull request goes to the server that owns the thread, each method is answered
/// under its own number, and the server's refusal arrives in words.
#[tokio::test]
async fn a_pull_request_is_read_through_the_server_that_owns_it() {
    use kiln_app::model::pull_request_panel::{
        PullRequestAnswer, PullRequestMethod, PullRequestTarget, ReadFailure,
    };
    let paired = paired_backend(None).await;
    let rx = paired.backend.subscribe();
    let environment = next(&rx, connected_in).await;
    assert!(environment.pull_request_checks, "Kiln's server says so");

    let read = |environment_id: &str| {
        // A host this server can't read, so nothing leaves this machine.
        let reference = serde_json::json!({
            "projectId": "none", "host": "git.example.com", "repository": "acme/app", "number": 7,
        });
        paired.backend.execute(Command::ReadPullRequest {
            target: PullRequestTarget {
                environment_id: EnvironmentId::new(environment_id),
                reference: serde_json::from_value(reference).unwrap(),
            },
            reads: vec![
                (PullRequestMethod::Detail, 41),
                (PullRequestMethod::Checks, 42),
                (PullRequestMethod::Activity, 43),
            ],
            invalidate: true,
        });
    };
    for (environment_id, failure) in [
        (
            paired.environment_id.as_str(),
            ReadFailure::Other("The server can't read pull requests from this host yet.".into()),
        ),
        ("elsewhere", ReadFailure::NotConnected),
    ] {
        read(environment_id);
        let mut answers = Vec::new();
        for _ in 0..3 {
            answers.push(
                next(&rx, |update| match update {
                    Update::PullRequestRead {
                        target,
                        request,
                        answer,
                    } if target.environment_id.as_str() == environment_id => {
                        Some((*request, answer.clone()))
                    }
                    _ => None,
                })
                .await,
            );
        }
        answers.sort_by_key(|(request, _)| *request);
        assert_eq!(
            answers,
            [
                (41, PullRequestAnswer::Detail(Err(failure.clone()))),
                (42, PullRequestAnswer::Checks(Err(failure.clone()))),
                (43, PullRequestAnswer::Activity(Err(failure))),
            ]
        );
    }
}

/// A watch's wake that started a run on the server reaches the app as what the agent was told.
#[tokio::test]
async fn what_a_watch_told_the_agent_comes_with_the_selected_thread() {
    use kiln_domain::pull_request_watch as watch;
    let paired = paired_backend(None).await;
    let rx = paired.backend.subscribe();
    next(&rx, connected_in).await;
    let url = "https://github.com/o/r/pull/7";
    let comment = format!("{url}#discussion_r1");
    let remark = watch::Remark {
        id: "c1".into(),
        author: Some("octo".into()),
        body: "Pass the clock in.".into(),
        created_at: "2026-12-01T10:00:00Z".into(),
        edited_at: None,
        url: Some(comment.clone()),
        path: None,
        review_state: None,
    };
    let report = watch::Report {
        changes: vec![watch::Change::Remarks(vec![remark])],
        next: serde_json::from_value(serde_json::json!({
            "startedAt": "2026-12-01T09:00:00Z", "headSha": "abc", "failedChecks": [],
            "passed": false, "passedChecks": [], "remarksThrough": "2026-12-01T09:00:00Z",
            "remarkIds": [], "conflicting": false, "wakes": 0,
        }))
        .unwrap(),
        exhausted: false,
    };
    let wake = watch::watch_message(7, url, "main", Some("abc"), &report);
    let mut notification = serde_json::to_value(&wake.notification).unwrap();
    notification["source"]["pullRequest"] = serde_json::json!({
        "host": "github.com", "repository": "o/r", "number": 7,
        "watchStartedAt": "2026-12-01T09:00:00Z", "headSha": null,
    });
    let project_id = ProjectId::new("p-watched");
    let folder = tempfile::tempdir().unwrap();
    paired.backend.execute(Command::CreateProject {
        environment_id: EnvironmentId::new(&paired.environment_id),
        project_id: project_id.clone(),
        title: "watched".into(),
        workspace_root: folder.path().display().to_string(),
    });
    next(&rx, |update| observed_project(update, &project_id).cloned()).await;
    for command in [
        serde_json::json!({
            "type": "thread.create", "createdBy": "user", "creationSource": "web",
            "commandId": "c-create", "threadId": "t-watched", "projectId": "p-watched",
            "title": "Watched",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-sonnet-5-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null,
        }),
        serde_json::json!({
            "type": "message.dispatch", "createdBy": "agent", "creationSource": "server",
            "commandId": "c-wake", "threadId": "t-watched", "messageId": "message:pr-watch:1",
            "text": wake.text, "notification": notification, "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
        }),
    ] {
        let command = serde_json::from_value(command).unwrap();
        let server = paired.server.orchestrator();
        server.dispatch(command).await.unwrap();
    }

    let thread = ThreadId::new("t-watched");
    paired.backend.select_thread(Some(thread.clone()));
    next(&rx, |update| match update {
        Update::WatchTold { thread_id, told } if *thread_id == thread => {
            told.of_comment(7, url, &comment).then_some(())
        }
        _ => None,
    })
    .await;
    paired.server.shutdown().await;
}

/// The switch moves before the server answers, so a refusal has to put it back: the watcher only
/// has the value it already sent. The refusal is real: this window's session may read access
/// requests but not change them.
#[tokio::test]
async fn a_refused_allow_access_requests_change_puts_the_switch_back() {
    let paired = paired_backend(Some(vec![
        AuthScope::OrchestrationRead,
        AuthScope::AccessRead,
    ]))
    .await;
    let PairedBackend {
        server,
        registry,
        backend,
        environment_id,
        ..
    } = paired;
    let rx = backend.subscribe();
    let held = next(&rx, |u| match u {
        Update::AccessRequestsChanged(requests) => Some(requests.clone()),
        _ => None,
    })
    .await;

    let mut window = AppState::default();
    window.apply(Update::AccessRequestsChanged(held.clone()));
    backend.execute(window.set_access_requests_enabled(!held.enabled));
    assert_eq!(window.access_requests().enabled, !held.enabled);

    let error = next(&rx, |u| match u {
        Update::ActionFailed { message } => Some(message.clone()),
        _ => None,
    })
    .await;
    assert!(
        error.starts_with("Could not change Allow access requests: "),
        "{error}"
    );
    let back = next(&rx, |u| match u {
        Update::AccessRequestsChanged(requests) => Some(requests.clone()),
        _ => None,
    })
    .await;
    window.apply(Update::AccessRequestsChanged(back));
    assert_eq!(window.access_requests(), &held);

    // With no server to ask, the switch goes back the same way.
    registry.remove(&environment_id).unwrap();
    backend.execute(window.set_access_requests_enabled(!held.enabled));
    let error = next(&rx, |u| match u {
        Update::ActionFailed { message } => Some(message.clone()),
        _ => None,
    })
    .await;
    assert_eq!(error, "This computer's server is not running.");
    let back = next(&rx, |u| match u {
        Update::AccessRequestsChanged(requests) => Some(requests.clone()),
        _ => None,
    })
    .await;
    window.apply(Update::AccessRequestsChanged(back));
    assert_eq!(window.access_requests(), &held);

    server.shutdown().await;
}

#[tokio::test]
async fn a_provider_refresh_that_cannot_reach_a_server_says_it_has_ended() {
    let PairedBackend {
        server,
        registry,
        backend,
        environment_id,
        ..
    } = paired_backend(None).await;
    let rx = backend.subscribe();
    next(&rx, |u| match u {
        Update::EnvironmentUpserted(env) if env.connection == ConnectionState::Connected => {
            Some(())
        }
        _ => None,
    })
    .await;

    // The server is gone, so the call fails.
    server.shutdown().await;
    backend.execute(Command::RefreshProviders);
    let error = next(&rx, refresh_ended).await.unwrap_err();
    assert!(
        error.starts_with("Could not refresh providers: "),
        "{error}"
    );

    // With no server to ask at all.
    registry.remove(&environment_id).unwrap();
    backend.execute(Command::RefreshProviders);
    let error = next(&rx, refresh_ended).await.unwrap_err();
    assert_eq!(
        error,
        "Could not refresh providers: this computer's server is not connected"
    );
}

#[tokio::test]
async fn a_provider_refreshs_checked_time_does_not_go_back_when_the_watcher_wakes_again() {
    // The newest `checkedAt` among the providers of an update.
    fn checked(update: &Update) -> Option<String> {
        let Update::ProviderSettings { settings, .. } = update else {
            return None;
        };
        let times = settings.providers.iter();
        times
            .filter_map(|p| p["checkedAt"].as_str().map(str::to_owned))
            .max()
    }

    let home = tempfile::tempdir().unwrap();
    stub_providers(home.path());
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let before = next(&rx, checked).await;

    launched.backend.execute(Command::RefreshProviders);
    let first = next(&rx, |u| checked(u).filter(|at| at > &before)).await;
    // The second refresh finds nothing new, so only its answer carries the new time.
    tokio::time::sleep(Duration::from_secs(2)).await;
    while rx.try_recv().is_ok() {}
    launched.backend.execute(Command::RefreshProviders);
    let refreshed = next(&rx, |u| checked(u).filter(|at| at > &first)).await;
    // Finding nothing new still ends the refresh.
    let ended = next(&rx, refresh_ended).await;
    assert_eq!(ended, Ok(()));

    // Another change to the config wakes the watcher, which derives the settings again.
    let on = next(&launched.backend.subscribe(), |u| match u {
        Update::LinkedEnvironmentsSetting(on) => Some(*on),
        _ => None,
    })
    .await;
    launched
        .backend
        .execute(Command::SetLinkedEnvironments { enabled: !on });
    let went_back = within("the setting to change", async {
        let mut went_back = None;
        loop {
            let update = rx.recv().await.expect("backend closed");
            if let Some(at) = checked(&update).filter(|at| at < &refreshed) {
                went_back = Some(at);
            }
            if matches!(update, Update::LinkedEnvironmentsSetting(now) if now != on) {
                break went_back;
            }
        }
    })
    .await;
    // The watcher publishes the providers after the switches: let that pass finish.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let went_back = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|u| checked(&u))
        .find(|at| at < &refreshed)
        .or(went_back);
    assert_eq!(went_back, None, "refreshed at {refreshed}");

    let held = next(&launched.backend.subscribe(), checked).await;
    assert!(held >= refreshed, "replayed {held}, refreshed {refreshed}");

    launched.shutdown().await;
}

/// The backend the app actually runs is a wrapper around `ClientBackend`: Settings must get a
/// session through it, with the scope the Telegram methods need.
#[tokio::test]
async fn telegram_settings_can_reach_the_apps_server() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let local = next(&rx, |u| connected(u, "Local").filter(|env| env.telegram)).await;

    let session = launched
        .backend
        .telegram_session(&local.id)
        .expect("a session");
    let status = within(
        "status",
        session.call(kiln_protocol::telegram::STATUS, serde_json::json!({})),
    )
    .await
    .unwrap();
    assert_eq!(status["botName"], serde_json::Value::Null);

    launched.shutdown().await;
}

#[tokio::test]
async fn a_bad_code_reports_an_error_and_adds_nothing() {
    let home = tempfile::tempdir().unwrap();
    let mut options = local_options(home.path());
    options.separate = None;
    let launched = launch(tokio::runtime::Handle::current(), options)
        .await
        .unwrap();
    let rx = launched.backend.subscribe();
    let Update::Snapshot(snapshot) = rx.recv().await.unwrap() else {
        panic!("first update is the snapshot");
    };
    assert!(snapshot.environments.is_empty());

    launched.backend.execute(Command::AddEnvironment {
        target: "not a link".into(),
        code: None,
    });
    let error = next(&rx, |u| match u {
        Update::AddEnvironmentFinished { error } => Some(error.clone()),
        _ => None,
    })
    .await;
    assert!(error.is_some_and(|e| e.contains("not a pairing link")));
}

/// The screen of `term` as text, one line per row.
#[tokio::test]
async fn adding_a_project_creates_it_on_the_server_and_refusals_come_back_as_errors() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    let folder = tempfile::tempdir().unwrap();
    let root = folder.path().display().to_string();
    let project_id = ProjectId::new("p-new");
    launched.backend.execute(Command::CreateProject {
        environment_id: local.id.clone(),
        project_id: project_id.clone(),
        title: "my-app".into(),
        workspace_root: root.clone(),
    });
    let project = next(&rx, |u| match u {
        Update::ProjectCreateFailed { message, .. } => panic!("refused: {message}"),
        _ => observed_project(u, &project_id).cloned(),
    })
    .await;
    assert_eq!(project.name, "my-app");
    assert_eq!(project.workspace_root, root);
    assert_eq!(project.environment_id, local.id);

    // The same folder again is refused by the server, and the message reaches the view.
    launched.backend.execute(Command::CreateProject {
        environment_id: local.id.clone(),
        project_id: ProjectId::new("p-dup"),
        title: "again".into(),
        workspace_root: root.clone(),
    });
    let message = next(&rx, |u| match u {
        Update::ProjectCreateFailed {
            project_id,
            message,
        } if project_id.as_str() == "p-dup" => Some(message.clone()),
        _ => None,
    })
    .await;
    assert!(message.contains("already exists"), "{message}");

    // Folder suggestions come from the same machine.
    let parent = folder.path().parent().unwrap().display().to_string();
    let leaf = folder
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let partial = format!("{parent}/{}", &leaf[..leaf.len().min(4)]);
    launched.backend.execute(Command::BrowseDirectory {
        environment_id: local.id.clone(),
        partial_path: partial.clone(),
    });
    let listing = next(&rx, |u| match u {
        Update::DirectoryBrowsed {
            partial_path,
            result,
            ..
        } if *partial_path == partial => Some(result.clone()),
        _ => None,
    })
    .await
    .unwrap();
    assert!(
        listing.entries.iter().any(|e| e.full_path == root),
        "{listing:?}"
    );

    // An unknown environment says so instead of hanging.
    launched.backend.execute(Command::CreateProject {
        environment_id: EnvironmentId::new("gone"),
        project_id: ProjectId::new("p-gone"),
        title: "x".into(),
        workspace_root: "/x".into(),
    });
    next(&rx, |u| match u {
        Update::ProjectCreateFailed { project_id, .. } if project_id.as_str() == "p-gone" => {
            Some(())
        }
        _ => None,
    })
    .await;

    launched.shutdown().await;
}

fn screen(term: &mut kiln_terminal::Terminal) -> String {
    term.snapshot()
        .rows
        .iter()
        .map(|row| {
            row.cells
                .iter()
                .map(|c| {
                    if c.text.is_empty() {
                        " "
                    } else {
                        c.text.as_str()
                    }
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_remote_terminal_streams_a_servers_shell_into_the_vt_and_takes_input() {
    use kiln_app::backend::TerminalRequest;
    use kiln_app::terminal::remote::{RemoteCommand, RemoteEvent, apply};

    let home = tempfile::tempdir().unwrap();
    let launched = within(
        "launching the app",
        launch(
            tokio::runtime::Handle::current(),
            local_options(home.path()),
        ),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    within("the first update", rx.recv()).await.unwrap();

    let remote_home = tempfile::tempdir().unwrap();
    let mut options = ServerOptions::new(remote_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.label = Some("Build box".into());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let remote = within("starting the remote server", app.serve(registry))
        .await
        .unwrap();
    let code = issue_pairing_credential(remote_home.path(), PairingOptions::default())
        .unwrap()
        .credential;
    launched.backend.execute(Command::AddEnvironment {
        target: remote.local_addr().to_string(),
        code: Some(code),
    });
    let build_box = next(&rx, |u| connected(u, "Build box")).await;

    let cwd = tempfile::tempdir().unwrap();
    let link = launched
        .backend
        .open_terminal(TerminalRequest {
            environment_id: build_box.id.clone(),
            thread_id: ThreadId::new("thread-1"),
            terminal_id: "term-1".into(),
            cwd: cwd.path().canonicalize().unwrap().display().to_string(),
            cols: 80,
            rows: 24,
        })
        .expect("the environment is known");

    // The pane's side: a VT fed from the stream, input forwarded back.
    let (mut term, _input) = kiln_terminal::Terminal::remote(
        kiln_terminal::Size { cols: 80, rows: 24 },
        kiln_terminal::Theme::default(),
    )
    .unwrap();
    link.commands
        .send(RemoteCommand::Write(b"printf 'mark-%s\\n' er\n".to_vec()))
        .await
        .unwrap();
    let wait = async {
        loop {
            let event = link.events.recv().await.expect("stream open");
            let RemoteEvent::Stream(event) = event else {
                panic!("only an agent's terminal can be missing");
            };
            apply(&mut term, &event);
            // The echo of the command line also says "mark-", only the output says "mark-er".
            if screen(&mut term)
                .lines()
                .any(|line| line.trim() == "mark-er")
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("the output never reached the VT:\n{}", screen(&mut term)));

    // Closing the tab stops the server-side shell.
    link.commands.send(RemoteCommand::Close).await.unwrap();
    within("stopping the remote server", remote.shutdown()).await;
    within("stopping the app", launched.shutdown()).await;
}

/// Project and thread management against a real server: every command is accepted and its
/// effect comes back through the shell stream.
#[tokio::test]
async fn renaming_archiving_and_removing_projects_and_threads_works_against_a_real_server() {
    let home = tempfile::tempdir().unwrap();
    stub_providers(home.path());
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    let folder = tempfile::tempdir().unwrap();
    let project_id = ProjectId::new("p-manage");
    launched.backend.execute(Command::CreateProject {
        environment_id: local.id.clone(),
        project_id: project_id.clone(),
        title: "before".into(),
        workspace_root: folder.path().display().to_string(),
    });
    next(&rx, |u| observed_project(u, &project_id).map(|_| ())).await;

    let project_state = |id: ProjectId, want: fn(&Project) -> bool| {
        move |u: &Update| observed_project(u, &id).filter(|p| want(p)).cloned()
    };
    launched.backend.execute(Command::RenameProject {
        project_id: project_id.clone(),
        title: "after".into(),
    });
    let renamed = next(
        &rx,
        project_state(project_id.clone(), |p| p.name == "after"),
    )
    .await;
    assert!(!renamed.archived);

    launched.backend.execute(Command::SetProjectArchived {
        project_id: project_id.clone(),
        archived: true,
    });
    next(&rx, project_state(project_id.clone(), |p| p.archived)).await;
    launched.backend.execute(Command::SetProjectArchived {
        project_id: project_id.clone(),
        archived: false,
    });
    next(&rx, project_state(project_id.clone(), |p| !p.archived)).await;

    // A thread: rename, archive, unarchive, delete.
    let thread_id = ThreadId::new("t-manage");
    launched.backend.execute(Command::LaunchThread {
        thread_id: thread_id.clone(),
        message_id: ItemId::new("m-manage"),
        environment_id: local.id.clone(),
        target: LaunchTarget::Project(project_id.clone()),
        text: "manage me".into(),
        model: ModelSelection::new(ProviderKind::ClaudeAgent, "claude-sonnet-5-5"),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::Root { branch: None },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    let thread_state = |id: ThreadId, want: fn(&ThreadShell) -> bool| {
        move |u: &Update| match u {
            Update::ThreadUpserted(t) if t.id == id && want(t) => Some(()),
            _ => None,
        }
    };
    next(&rx, thread_state(thread_id.clone(), |_| true)).await;
    launched.backend.execute(Command::RenameThread {
        thread_id: thread_id.clone(),
        title: "Plan".into(),
    });
    next(&rx, thread_state(thread_id.clone(), |t| t.title == "Plan")).await;
    launched.backend.execute(Command::ArchiveThread {
        thread_id: thread_id.clone(),
    });
    // A real server drops an archived thread from the live shell stream (T3 lists them
    // separately); the view keeps what it archived itself.
    next(&rx, |u| {
        matches!(u, Update::ThreadRemoved(id) if *id == thread_id).then_some(())
    })
    .await;
    launched.backend.execute(Command::UnarchiveThread {
        thread_id: thread_id.clone(),
    });
    next(&rx, thread_state(thread_id.clone(), |t| !t.archived)).await;
    launched.backend.execute(Command::DeleteThread {
        thread_id: thread_id.clone(),
    });
    next(&rx, |u| {
        matches!(u, Update::ThreadRemoved(id) if *id == thread_id).then_some(())
    })
    .await;

    // Removing the project takes it out; the folder stays.
    launched.backend.execute(Command::DeleteProject {
        project_id: project_id.clone(),
    });
    next(&rx, |u| {
        matches!(u, Update::ProjectRemoved(id) if *id == project_id).then_some(())
    })
    .await;
    assert!(folder.path().exists());
}

/// A git repository with one commit on `main`.
fn repository() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-b", "main"]);
    std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "initial"]);
    dir
}

/// The app's server offers Claude when its CLI is found: see `stub_providers`.
fn claude() -> ModelSelection {
    ModelSelection::new(ProviderKind::ClaudeAgent, "claude-sonnet-5-5")
}

#[tokio::test]
async fn a_drafts_first_send_launches_a_thread_in_a_new_worktree_and_in_no_project() {
    let home = tempfile::tempdir().unwrap();
    stub_providers(home.path());
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    // The app's server says where it keeps "No project" threads.
    let local = next(&rx, |u| match u {
        Update::EnvironmentUpserted(e)
            if e.label == "Local"
                && e.connection == ConnectionState::Connected
                && e.scratch_root.is_some() =>
        {
            Some(e.clone())
        }
        _ => None,
    })
    .await;

    let repo = repository();
    let root = repo.path().canonicalize().unwrap().display().to_string();
    let project_id = ProjectId::new("p-repo");
    launched.backend.execute(Command::CreateProject {
        environment_id: local.id.clone(),
        project_id: project_id.clone(),
        title: "repo".into(),
        workspace_root: root.clone(),
    });
    next(&rx, |u| observed_project(u, &project_id).map(|_| ())).await;

    // The draft's pickers come from the project's refs.
    launched.backend.execute(Command::LoadRefs {
        environment_id: local.id.clone(),
        cwd: root.clone(),
        query: String::new(),
        cursor: 0,
    });
    let refs = next(&rx, |u| match u {
        Update::RefsLoaded {
            cwd, result: Ok(r), ..
        } if *cwd == root => Some(r.clone()),
        _ => None,
    })
    .await;
    assert!(refs.is_repo);
    assert!(
        refs.refs
            .iter()
            .any(|r| r.name == "main" && r.current && !r.is_remote),
        "{refs:?}"
    );

    for (id, name, expected) in [
        ("t-worktree", None, "kiln/add-a-changelog"),
        ("t-named", Some("fix/NT1"), "fix/NT1"),
    ] {
        // First send into a new worktree: the server makes the branch and the worktree.
        let thread_id = ThreadId::new(id);
        launched.backend.execute(Command::LaunchThread {
            thread_id: thread_id.clone(),
            message_id: ItemId::new(format!("message-{id}")),
            environment_id: local.id.clone(),
            target: LaunchTarget::Project(project_id.clone()),
            text: "add a changelog".into(),
            model: claude(),
            runtime_mode: RuntimeMode::FullAccess,
            workspace: WorkspacePlan::Worktree {
                base_ref: "main".into(),
                branch: name.map(str::to_owned),
                start_from_origin: false,
            },
            attachments: Vec::new(),
            surface: Surface::Chat,
        });
        let shell = next(&rx, |u| match u {
            Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),

            Update::ThreadUpserted(t)
                if t.id == thread_id
                    && t.worktree_path.is_some()
                    && t.branch.as_deref() == Some(expected) =>
            {
                Some(t.clone())
            }
            _ => None,
        })
        .await;
        assert_eq!(shell.project_id, project_id);
        let branch = shell.branch.clone().expect("the thread has a branch");
        let worktree = shell.worktree_path.clone().unwrap();
        assert!(std::path::Path::new(&worktree).is_dir(), "{worktree}");
        assert_ne!(worktree, root, "a new worktree, not the project folder");
        assert!(
            std::path::Path::new(&worktree).starts_with(home.path()),
            "worktrees live under the server's home: {worktree}"
        );
        let checked_out = std::process::Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&worktree)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&checked_out.stdout).trim(),
            branch,
            "the worktree has the thread's branch checked out"
        );
    }

    // The same draft in the current checkout binds the thread to the branch checked out.
    let thread_id = ThreadId::new("t-checkout");
    launched.backend.execute(Command::LaunchThread {
        thread_id: thread_id.clone(),
        message_id: ItemId::new("m-2"),
        environment_id: local.id.clone(),
        target: LaunchTarget::Project(project_id.clone()),
        text: "look around".into(),
        model: claude(),
        runtime_mode: RuntimeMode::ApprovalRequired,
        workspace: WorkspacePlan::Root {
            branch: Some("main".into()),
        },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    let shell = next(&rx, |u| match u {
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        Update::ThreadUpserted(t) if t.id == thread_id => Some(t.clone()),
        _ => None,
    })
    .await;
    assert_eq!(shell.branch.as_deref(), Some("main"));
    assert_eq!(shell.worktree_path, None);
    assert_eq!(shell.runtime_mode, RuntimeMode::ApprovalRequired);

    // With no project, the server's "No project" project is made on first use.
    let thread_id = ThreadId::new("t-none");
    launched.backend.execute(Command::LaunchThread {
        thread_id: thread_id.clone(),
        message_id: ItemId::new("m-3"),
        environment_id: local.id.clone(),
        target: LaunchTarget::NoProject,
        text: "what is a worktree".into(),
        model: claude(),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::Root { branch: None },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    let scratch = next(&rx, |u| match u {
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        Update::ThreadUpserted(t) if t.id == thread_id => Some(t.project_id.clone()),
        _ => None,
    })
    .await;
    assert_ne!(scratch, project_id);

    // A manually created checkout is listed, confirmed in its own folder, and launchable.
    let siblings = tempfile::tempdir().unwrap();
    let manual = siblings.path().canonicalize().unwrap().join("manual");
    let output = std::process::Command::new("git")
        .args(["worktree", "add", "-qb", "manual", manual.to_str().unwrap()])
        .current_dir(repo.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let read = |cwd: String, branch: Option<String>| {
        let request_id = uuid::Uuid::new_v4();
        launched.backend.execute(Command::ReadDraftWorktrees {
            request_id,
            environment_id: local.id.clone(),
            cwd,
            cursor: 0,
            branch,
        });
        next(&rx, move |u| match u {
            Update::DraftWorktreesRead {
                request_id: id,
                result,
            } if *id == request_id => Some(result.clone().unwrap()),
            _ => None,
        })
    };
    let listed = read(root.clone(), None).await;
    assert!(listed.refs.iter().all(|r| !r.is_remote));
    let pick = listed
        .refs
        .into_iter()
        .find(|r| r.name == "manual")
        .unwrap();
    let path = pick.worktree_path.unwrap();
    assert_eq!(std::path::Path::new(&path), manual);
    let live = read(path.clone(), Some(pick.name.clone())).await;
    assert_eq!(live.refs.len(), 1);
    assert!(live.refs[0].current);
    assert_eq!(live.refs[0].name, pick.name);
    let thread_id = ThreadId::new("t-manual");
    launched.backend.execute(Command::LaunchThread {
        thread_id: thread_id.clone(),
        message_id: ItemId::new("m-manual"),
        environment_id: local.id.clone(),
        target: LaunchTarget::Project(project_id.clone()),
        text: "work here".into(),
        model: claude(),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::ExistingWorktree {
            worktree_path: path.clone(),
            branch: Some(pick.name.clone()),
        },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    let shell = next(&rx, |u| match u {
        Update::LaunchFailed {
            thread_id: id,
            message,
        } if *id == thread_id => panic!("launch refused: {message}"),
        Update::ThreadUpserted(t) if t.id == thread_id => Some(t.clone()),
        _ => None,
    })
    .await;
    assert_eq!(shell.branch.as_deref(), Some(pick.name.as_str()));
    assert_eq!(shell.worktree_path.as_deref(), Some(path.as_str()));

    // A refusal comes back as a failed launch, never a half-made thread.
    launched.backend.execute(Command::LaunchThread {
        thread_id: ThreadId::new("t-bad"),
        message_id: ItemId::new("m-4"),
        environment_id: local.id.clone(),
        target: LaunchTarget::Project(project_id),
        text: "x".into(),
        model: claude(),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::ExistingWorktree {
            worktree_path: "/no/such/worktree".into(),
            branch: None,
        },
        attachments: Vec::new(),
        surface: Surface::Chat,
    });
    let message = next(&rx, |u| match u {
        Update::LaunchFailed { thread_id, message } if thread_id.as_str() == "t-bad" => {
            Some(message.clone())
        }
        _ => None,
    })
    .await;
    assert!(message.contains("does not exist"), "{message}");

    launched.shutdown().await;
}

#[tokio::test]
async fn a_projects_repository_and_a_large_repositorys_refs_come_through_the_apps_server() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    // A checkout of acme/widgets with more branches than one page holds.
    let repo = repository();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["remote", "add", "origin", "git@github.com:Acme/Widgets.git"]);
    for n in 0..130 {
        git(&["update-ref", &format!("refs/heads/topic-{n:03}"), "HEAD"]);
    }
    let root = repo.path().canonicalize().unwrap().display().to_string();
    let project_id = ProjectId::new("p-widgets");
    launched.backend.execute(Command::CreateProject {
        environment_id: local.id.clone(),
        project_id: project_id.clone(),
        title: "widgets".into(),
        workspace_root: root.clone(),
    });
    let project = next(&rx, |u| observed_project(u, &project_id).cloned()).await;
    // The first update may predate the server's lookup; the identity follows on the next one.
    let project = if project.repository_key.is_some() {
        project
    } else {
        next(&rx, |u| {
            observed_project(u, &project_id)
                .filter(|p| p.repository_key.is_some())
                .cloned()
        })
        .await
    };
    assert_eq!(
        project.repository_key.as_deref(),
        Some("github.com/acme/widgets")
    );
    assert_eq!(project.repository_name.as_deref(), Some("Acme/Widgets"));
    assert!(
        project.repository_at_root,
        "the project is the repository's top level"
    );

    // The first page holds a hundred refs and says there are more.
    let ask = |query: &str, cursor: u64| {
        launched.backend.execute(Command::LoadRefs {
            environment_id: local.id.clone(),
            cwd: root.clone(),
            query: query.to_owned(),
            cursor,
        })
    };
    let wait = |query: &'static str, cursor: u64| {
        next(&rx, move |u| match u {
            Update::RefsLoaded {
                query: q,
                cursor: c,
                result: Ok(list),
                ..
            } if q == query && *c == cursor => Some(list.clone()),
            _ => None,
        })
    };
    ask("", 0);
    let first = wait("", 0).await;
    assert_eq!(first.refs.len(), 100);
    assert_eq!(first.total_count, 131, "main and 130 topics");
    assert_eq!(first.next_cursor, Some(100));

    ask("", 100);
    let second = wait("", 100).await;
    assert_eq!(second.refs.len(), 31);
    assert_eq!(second.next_cursor, None);

    // The machine searches: only matching refs, with their own count.
    ask("topic-12", 0);
    let found = wait("topic-12", 0).await;
    assert_eq!(found.total_count, 10, "topic-120 … topic-129");
    assert!(found.refs.iter().all(|r| r.name.contains("topic-12")));

    launched.shutdown().await;
}

#[tokio::test]
async fn a_workspaces_files_are_listed_folder_by_folder_and_read_through_the_server() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    // A repository with a nested folder, an ignored folder, a binary file and a file over the
    // server's read limit.
    let repo = repository();
    let dir = repo.path();
    std::fs::create_dir_all(dir.join("src/ui")).unwrap();
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("src/ui/mod.rs"), "// ui\n").unwrap();
    std::fs::write(dir.join("build/out.txt"), "x").unwrap();
    std::fs::write(dir.join("logo.bin"), [0u8, 1, 2, 3, 0, 9]).unwrap();
    std::fs::write(dir.join("big.txt"), "y".repeat(1_100_000)).unwrap();
    let cwd = dir.canonicalize().unwrap().display().to_string();

    let list = |directory: &str| {
        launched.backend.execute(Command::ListDirectory {
            environment_id: local.id.clone(),
            cwd: cwd.clone(),
            directory: directory.into(),
        });
    };
    let listing = |directory: &'static str| {
        let rx = rx.clone();
        async move {
            next(&rx, |u| match u {
                Update::DirectoryListed {
                    directory: d,
                    result,
                    ..
                } if d == directory => Some(result.clone()),
                _ => None,
            })
            .await
        }
    };

    // The top level holds only its own children, folders and files, with git's ignore flag.
    list("");
    let top = listing("").await.unwrap();
    let find = |entries: &[FileEntry], path: &str| entries.iter().find(|e| e.path == path).cloned();
    assert_eq!(
        find(&top, "src").map(|e| e.kind),
        Some(EntryKind::Directory)
    );
    assert!(find(&top, "README.md").is_some_and(|e| e.kind == EntryKind::File && !e.ignored));
    assert!(find(&top, "build").is_some_and(|e| e.ignored), "{top:?}");
    assert!(find(&top, ".git").is_none());
    assert!(
        find(&top, "src/main.rs").is_none(),
        "no deeper paths: {top:?}"
    );

    // A folder is listed when asked for.
    list("src");
    let src = listing("src").await.unwrap();
    assert_eq!(
        src.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
        ["src/main.rs", "src/ui"]
    );

    // A folder that is not there says why instead of hanging.
    list("nope");
    let missing = listing("nope").await;
    assert!(missing.is_err(), "{missing:?}");

    let read = |path: &str| {
        launched.backend.execute(Command::ReadFile {
            environment_id: local.id.clone(),
            cwd: cwd.clone(),
            path: path.into(),
        });
    };
    let body = |path: &'static str| {
        let rx = rx.clone();
        async move {
            next(&rx, |u| match u {
                Update::FileRead {
                    path: p, result, ..
                } if p == path => Some(result.clone()),
                _ => None,
            })
            .await
        }
    };

    read("src/main.rs");
    assert_eq!(
        body("src/main.rs").await,
        Ok(FileBody::Text {
            contents: "fn main() {}\n".into(),
            byte_length: 13,
            truncated: false,
        })
    );

    // Not text: the answer is a binary file with its size, not an error.
    read("logo.bin");
    assert_eq!(
        body("logo.bin").await,
        Ok(FileBody::Binary {
            byte_length: Some(6)
        })
    );

    // Past the read limit the server cuts the text off and says so.
    read("big.txt");
    let Ok(FileBody::Text {
        contents,
        byte_length,
        truncated,
    }) = body("big.txt").await
    else {
        panic!("expected text");
    };
    assert!(truncated && byte_length == 1_100_000 && contents.len() < 1_100_000);

    // A missing file and a path that leaves the workspace are errors with a reason.
    read("gone.rs");
    assert!(body("gone.rs").await.is_err());
    read("../outside.txt");
    assert!(body("../outside.txt").await.is_err());

    launched.shutdown().await;
}

/// A repository with `main` pushed to a local bare `origin`: nothing here reaches a network.
fn repository_with_origin() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let (remote, repo) = (root.join("remote.git"), root.join("repo"));
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    git(&remote, &["init", "-q", "--bare", "-b", "main"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@e.c"]);
    git(&repo, &["config", "user.name", "T"]);
    std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
    (dir, repo)
}

#[tokio::test]
async fn a_git_action_runs_on_the_apps_server_and_reports_each_step() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let local = next(&rx, |u| connected(u, "Local")).await;
    let (_dir, repo) = repository_with_origin();
    let cwd = repo.display().to_string();
    let thread_id = ThreadId::new("t-git");
    std::fs::write(repo.join("b.txt"), "b\n").unwrap();

    launched.backend.execute(Command::LoadGitStatus {
        thread_id: thread_id.clone(),
        environment_id: local.id.clone(),
        cwd: cwd.clone(),
    });
    let before = next(&rx, |u| match u {
        Update::GitStatusLoaded { result: Ok(s), .. } => Some(s.clone()),
        _ => None,
    })
    .await;
    assert!(before.is_repo && before.is_default_ref);
    assert_eq!(before.files.len(), 1);
    assert_eq!(before.files[0].path, "b.txt");

    // Commit on a new branch and push it (a message is given, so no model is asked; no pull
    // request, so no host is).
    launched.backend.execute(Command::RunGitAction {
        thread_id: thread_id.clone(),
        environment_id: local.id.clone(),
        cwd: cwd.clone(),
        project_id: ProjectId::new("p-git"),
        action_id: "a-1".into(),
        action: GitAction::CommitPush,
        commit_message: Some("Add b".into()),
        feature_branch: true,
        file_paths: None,
    });
    let mut labels = vec![];
    let finished = next(&rx, |u| match u {
        Update::GitActionProgress {
            label: Some(label), ..
        } => {
            labels.push(label.clone());
            None
        }
        Update::GitActionFinished { result, .. } => Some(result.clone()),
        _ => None,
    })
    .await
    .expect("the action succeeds");
    assert_eq!(
        labels,
        ["Preparing feature branch...", "Committing...", "Pushing..."]
    );
    assert_eq!(finished.created_branch.as_deref(), Some("feature/add-b"));
    assert!(
        finished.notice.title.starts_with("Pushed ")
            && finished.notice.title.ends_with("origin/feature/add-b"),
        "{:?}",
        finished.notice
    );
    // A push with no pull request offers to make one.
    assert_eq!(
        finished.notice.cta,
        Cta::Run {
            label: "Create change request".into(),
            action: GitAction::CreatePr
        }
    );

    launched.backend.execute(Command::LoadGitStatus {
        thread_id,
        environment_id: local.id.clone(),
        cwd,
    });
    let after = next(&rx, |u| match u {
        Update::GitStatusLoaded { result: Ok(s), .. } => Some(s.clone()),
        _ => None,
    })
    .await;
    assert_eq!(after.branch.as_deref(), Some("feature/add-b"));
    assert!(after.has_upstream && after.files.is_empty());
    assert_eq!((after.ahead, after.behind), (0, 0));
    assert!(!after.is_default_ref);

    // A refusal is a message, not a hang.
    launched.backend.execute(Command::RunGitAction {
        thread_id: ThreadId::new("t-git"),
        environment_id: local.id.clone(),
        cwd: repo.display().to_string(),
        project_id: ProjectId::new("p-git"),
        action_id: "a-2".into(),
        action: GitAction::Push,
        commit_message: None,
        feature_branch: true,
        file_paths: None,
    });
    let refused = next(&rx, |u| match u {
        Update::GitActionFinished {
            action_id, result, ..
        } if action_id == "a-2" => Some(result.clone()),
        _ => None,
    })
    .await;
    assert_eq!(
        refused.unwrap_err(),
        "Git manager failed in runStackedAction: Feature-branch checkout is only supported for commit actions."
    );
}

const PNG: &[u8] =
    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";

fn outgoing(name: &str, mime: &str, bytes: &[u8]) -> kiln_client::attachments::OutgoingAttachment {
    kiln_client::attachments::OutgoingAttachment {
        name: name.into(),
        mime_type: mime.into(),
        bytes: std::sync::Arc::from(bytes),
    }
}

/// The message item of a thread with attachments, as the transcript receives it.
fn message_with_attachments(
    thread: &ThreadId,
    item: &ItemId,
) -> impl FnMut(&Update) -> Option<Vec<MessageAttachment>> {
    let (thread, item) = (thread.clone(), item.clone());
    move |update| match update {
        Update::ItemUpserted {
            thread_id,
            item: incoming,
        } if *thread_id == thread && incoming.id == item => match &incoming.kind {
            ItemKind::UserMessage { attachments, .. } if !attachments.is_empty() => {
                Some(attachments.clone())
            }
            _ => None,
        },
        // A thread opened after its first message arrives as a whole transcript.
        Update::TranscriptLoaded { thread_id, items } if *thread_id == thread => {
            items.iter().find_map(|i| match &i.kind {
                ItemKind::UserMessage { attachments, .. }
                    if i.id == item && !attachments.is_empty() =>
                {
                    Some(attachments.clone())
                }
                _ => None,
            })
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_drafts_attachments_are_uploaded_with_the_launch_and_a_followup_can_fetch_them_back() {
    let home = tempfile::tempdir().unwrap();
    stub_providers(home.path());
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    let thread_id = ThreadId::new("t-attach");
    launched.backend.select_thread(Some(thread_id.clone()));
    launched.backend.execute(Command::LaunchThread {
        thread_id: thread_id.clone(),
        message_id: ItemId::new("m-attach"),
        environment_id: local.id.clone(),
        target: LaunchTarget::NoProject,
        text: "what is this".into(),
        model: claude(),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::Root { branch: None },
        attachments: vec![
            outgoing("pixel.png", "image/png", PNG),
            outgoing("notes.txt", "text/plain", b"hello"),
        ],
        surface: Surface::Chat,
    });
    let sent = next(&rx, |u| match u {
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        other => message_with_attachments(&thread_id, &ItemId::new("m-attach"))(other),
    })
    .await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].kind, AttachmentKind::Image);
    assert_eq!(sent[1].kind, AttachmentKind::File);
    assert!(
        !sent[0].id.starts_with("pending-") && !sent[0].id.starts_with("local-"),
        "the server claimed the upload into the thread: {}",
        sent[0].id
    );
    assert!(sent[0].local.is_none() && sent[0].needs_fetch());

    // The thumbnail comes back through a signed asset URL.
    launched.backend.execute(Command::LoadAttachment {
        thread_id: thread_id.clone(),
        attachment: sent[0].clone(),
    });
    let bytes = next(&rx, |u| match u {
        Update::AttachmentLoaded {
            attachment_id,
            result,
        } if *attachment_id == sent[0].id => Some(result.clone().expect("the image loads")),
        _ => None,
    })
    .await;
    assert_eq!(&*bytes, PNG);

    launched.shutdown().await;
}

#[tokio::test]
async fn a_message_whose_upload_fails_is_not_sent_and_says_why() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    assert!(matches!(rx.recv().await.unwrap(), Update::Snapshot(_)));
    let local = next(&rx, |u| connected(u, "Local")).await;

    launched.backend.execute(Command::LaunchThread {
        thread_id: ThreadId::new("t-refused"),
        message_id: ItemId::new("m-refused"),
        environment_id: local.id.clone(),
        target: LaunchTarget::NoProject,
        text: "x".into(),
        model: claude(),
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::Root { branch: None },
        // Over the 10 MB image limit: refused before any byte is sent.
        attachments: vec![outgoing(
            "big.png",
            "image/png",
            &vec![0u8; 11 * 1024 * 1024],
        )],
        surface: Surface::Chat,
    });
    let message = next(&rx, |u| match u {
        Update::LaunchFailed { message, .. } => Some(message.clone()),
        _ => None,
    })
    .await;
    assert!(
        message.contains("big.png") && message.contains("10 MB"),
        "{message}"
    );
    launched.shutdown().await;
}

#[tokio::test]
async fn a_thread_of_a_linked_machine_is_read_through_the_apps_server() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    let local = next(&rx, |u| connected(u, "Local")).await;

    // The app's server links to a second one of ours.
    let remote_home = tempfile::tempdir().unwrap();
    let mut options = ServerOptions::new(remote_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.label = Some("Build box".into());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let remote = app.serve(registry).await.unwrap();
    let code = issue_pairing_credential(
        remote_home.path(),
        PairingOptions {
            access: Some(kiln_protocol::peer::McpClientAccess::ReadOnly),
            purpose: Some(kiln_protocol::peer::PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    launched.backend.execute(Command::LinkEnvironment {
        target: format!("http://{}", remote.local_addr()),
        code: Some(code),
        access: LinkAccess::ReadOnly,
        link_back: None,
    });
    let linked = next(&rx, |u| match u {
        Update::LinksLoaded(links) => links.first().cloned(),
        Update::LinkEnvironmentFinished { error: Some(e), .. } => panic!("linking failed: {e}"),
        _ => None,
    })
    .await;

    // Reading a thread the machine does not have: the relay's own refusal comes back, typed.
    let id = linked_thread_id(&local.id, &linked.environment_id, "no-such-thread");
    launched.backend.select_thread(Some(id.clone()));
    launched.backend.execute(Command::OpenLinkedThread {
        id: id.clone(),
        via: local.id.clone(),
        environment_id: linked.environment_id.clone(),
        thread_id: ThreadId::new("no-such-thread"),
    });
    let read = next(&rx, |u| match u {
        Update::LinkedRead { thread_id, read } if *thread_id == id && read.error.is_some() => {
            Some(read.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(
        read.error.unwrap().reason,
        kiln_client::linked::ReadFailure::ThreadNotFound
    );
    assert!(!read.loaded);
}

#[tokio::test]
async fn linking_both_ways_leaves_each_machine_linked_to_the_other() {
    let home = tempfile::tempdir().unwrap();
    let launched = launch(
        tokio::runtime::Handle::current(),
        local_options(home.path()),
    )
    .await
    .unwrap();
    let rx = launched.backend.subscribe();
    next(&rx, |u| connected(u, "Local")).await;

    let remote_home = tempfile::tempdir().unwrap();
    let mut options = ServerOptions::new(remote_home.path().to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.label = Some("Build box".into());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    let remote = app.serve(registry).await.unwrap();
    let code = issue_pairing_credential(
        remote_home.path(),
        PairingOptions {
            access: Some(kiln_protocol::peer::McpClientAccess::FullAccess),
            purpose: Some(kiln_protocol::peer::PairingPurpose::PeerLink),
            ..PairingOptions::default()
        },
    )
    .unwrap()
    .credential;
    launched.backend.execute(Command::LinkEnvironment {
        target: format!("http://{}", remote.local_addr()),
        code: Some(code),
        access: LinkAccess::FullAccess,
        link_back: Some(LinkAccess::Auto),
    });
    let notice = next(&rx, |u| match u {
        Update::LinkEnvironmentFinished { error: Some(e), .. } => panic!("linking failed: {e}"),
        Update::LinkEnvironmentFinished { notice, .. } => Some(notice.clone()),
        _ => None,
    })
    .await;
    assert!(
        notice
            .as_deref()
            .unwrap_or_default()
            .ends_with("linked back to this machine."),
        "{notice:?}"
    );
    let back = kiln_server::peer::PeerLinks::open_in_home(remote_home.path()).unwrap();
    let links = back.list().await.unwrap();
    assert_eq!(links.len(), 1, "the build box links back");
    assert_eq!(
        links[0].link.access,
        kiln_protocol::peer::McpClientAccess::Auto
    );
}

/// IMP2: the wizard's engine against the app's own server, with transcripts in temp config
/// folders: the sessions are listed by folder, the ticked one is imported, and its thread shows.
#[tokio::test]
async fn cli_sessions_are_listed_imported_and_shown_as_a_thread() {
    use kiln_app::model::import::{
        ImportEvent, ImportRequest, ImportWizard, Source, SourceRequest, Step,
    };
    let agents = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let transcript = agents.path().join("claude/projects/-work/sess-1.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let lines = [
        serde_json::json!({"type": "user", "timestamp": "2026-12-01T09:00:00Z",
            "sessionId": "sess-1", "cwd": folder.path(), "entrypoint": "cli",
            "message": {"role": "user", "content": "Fix the build"}}),
        serde_json::json!({"type": "assistant", "timestamp": "2026-12-01T09:00:05Z",
            "sessionId": "sess-1", "message": {"role": "assistant", "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "On it."}]}}),
    ];
    let text: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    std::fs::write(&transcript, text.join("\n") + "\n").unwrap();

    let home = tempfile::tempdir().unwrap();
    let mut server = ServerOptions::new(home.path().to_path_buf());
    server.host = "127.0.0.1".into();
    server.port = 0;
    server.started_by_app = true;
    server.session_env = Some(kiln_server::import::sessions::SessionEnv {
        home: agents.path().join("home"),
        vars: vec![(
            "CLAUDE_CONFIG_DIR".into(),
            agents.path().join("claude").display().to_string(),
        )],
        temp_folders: Vec::new(),
    });
    let server = App::open(server).unwrap();
    let registry = server.default_registry();
    let server = server.serve(registry).await.unwrap();
    let options = local_options(home.path());
    let launched = launch(tokio::runtime::Handle::current(), options)
        .await
        .unwrap();
    let rx = launched.backend.subscribe();
    next(&rx, |u| connected(u, "Local")).await;

    let mut wizard = ImportWizard::new(false);
    wizard.choose_source(Source::Sessions);
    let Some(ImportRequest::Load(request)) = wizard.load("", "", "") else {
        panic!("loading sends a request");
    };
    assert_eq!(
        request,
        SourceRequest::Sessions {
            include_older: false
        }
    );
    launched
        .backend
        .execute(Command::Import(ImportRequest::Load(request)));
    let loaded = next(&rx, |u| match u {
        Update::Import(ImportEvent::Loaded(result)) => Some(result.clone()),
        _ => None,
    })
    .await
    .expect("the sessions load");
    assert_eq!(loaded.catalog.projects.len(), 1);
    assert_eq!(loaded.catalog.projects[0].threads[0].title, "Fix the build");
    wizard.apply(ImportEvent::Loaded(Ok(loaded)));
    assert_eq!(wizard.step, Step::Choose);

    // Tick the folder; the folder is not a project yet, so a new one is made on it.
    let project = wizard.loaded.as_ref().unwrap().catalog.projects[0]
        .id
        .clone();
    wizard.toggle_folder(&project);
    wizard.advance();
    wizard.advance();
    let Some(request) = wizard.advance() else {
        panic!("the review step imports");
    };
    launched.backend.execute(Command::Import(request));
    let finished = next(&rx, |u| match u {
        Update::Import(ImportEvent::Finished(done)) => Some(done.clone()),
        _ => None,
    })
    .await;
    assert_eq!(finished.error, None);
    assert_eq!(finished.report.threads.len(), 1, "{:?}", finished.report);
    assert_eq!(
        finished.report.threads[0].outcome,
        kiln_client::import::engine::ThreadOutcome::Imported,
        "{:?}",
        finished.report
    );
    let shown = next(&rx, |u| match u {
        Update::ThreadUpserted(t) if t.title == "Fix the build" => Some(t.clone()),
        _ => None,
    })
    .await;
    assert_eq!(shown.id.as_str(), "import:claudeAgent:sess-1");
    launched.shutdown().await;
    server.shutdown().await;
}

/// Settings whose Claude is the server tests' stand-in CLI, which records each launch in a
/// numbered folder of `launches`.
fn stand_in_claude(home: &std::path::Path, launches: &std::path::Path) {
    let program = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../kiln-server/tests/support/stand-in-claude"
    );
    let settings = serde_json::json!({"providerInstances": {
        "claudeAgent": {
            "driver": "claudeAgent",
            "config": {"binaryPath": program, "homePath": home.join("claude").display().to_string()},
            "environment": [{"name": "KILN_STAND_IN", "sensitive": false,
                             "value": launches.display().to_string()}],
        },
        "codex": {"driver": "codex", "config": {"binaryPath": "/usr/bin/false"}},
    }});
    std::fs::write(home.join("settings.json"), settings.to_string()).unwrap();
}

/// How often the stand-in was started for the user, rather than to be probed, once that is at least
/// `expected` times. Told by what only those are given: a launch exists, and its terminal shows
/// it, before it has written its arguments.
async fn interactive_launches(launches: &std::path::Path, expected: usize) -> usize {
    let count = || {
        (1..)
            .map(|n: u32| launches.join(n.to_string()))
            .take_while(|dir| dir.exists())
            .filter(|dir| {
                let args = std::fs::read_to_string(dir.join("args")).unwrap_or_default();
                let opens = |arg| arg == "--session-id" || arg == "--resume";
                args.split('\0').any(opens) && !args.contains("stream-json")
            })
            .count()
    };
    within("the CLI", async {
        while count() < expected {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    count()
}

async fn serve(home: &std::path::Path, label: &str) -> kiln_server::RunningServer {
    let mut options = ServerOptions::new(home.to_path_buf());
    options.host = "127.0.0.1".into();
    options.port = 0;
    options.label = Some(label.into());
    let app = App::open(options).unwrap();
    let registry = app.default_registry();
    within("starting a server", app.serve(registry))
        .await
        .unwrap()
}

fn terminal_launch(thread: &str, environment: &Environment, model: ModelSelection) -> Command {
    Command::LaunchThread {
        thread_id: ThreadId::new(thread),
        message_id: ItemId::new(format!("message-{thread}")),
        environment_id: environment.id.clone(),
        target: LaunchTarget::NoProject,
        text: "look around".into(),
        model,
        runtime_mode: RuntimeMode::FullAccess,
        workspace: WorkspacePlan::Root { branch: None },
        attachments: Vec::new(),
        surface: Surface::Terminal,
    }
}

/// The app's machine and another one, with what each says of its Terminal threads.
async fn both_machines(rx: &async_channel::Receiver<Update>) -> [Environment; 2] {
    let mut found = [None, None];
    next(rx, |update| {
        for (slot, label) in found.iter_mut().zip(["Local", "Build box"]) {
            if let Some(environment) = connected(update, label) {
                *slot = environment
                    .terminal_threads
                    .is_some()
                    .then_some(environment);
            }
        }
        match &found {
            [Some(local), Some(remote)] => Some([local.clone(), remote.clone()]),
            _ => None,
        }
    })
    .await
}

/// Waits until the server has told the app of the thread.
async fn thread_known(rx: &async_channel::Receiver<Update>, thread: &str) {
    next(rx, |u| match u {
        Update::ThreadUpserted(shell) => (shell.id.as_str() == thread).then_some(()),
        Update::Snapshot(known) => known
            .threads
            .iter()
            .any(|shell| shell.id.as_str() == thread)
            .then_some(()),
        _ => None,
    })
    .await;
}

/// The process of the CLI a thread's pane shows. `missing`: whether the pane first heard that
/// there is none yet.
async fn attached_pid(link: &kiln_app::terminal::remote::RemoteLink) -> (i64, bool) {
    use kiln_app::terminal::remote::RemoteEvent;
    use kiln_protocol::terminal::TerminalAttachStreamEvent as Event;
    let mut missing = false;
    loop {
        match within("the terminal", link.events.recv()).await.unwrap() {
            RemoteEvent::Missing => missing = true,
            RemoteEvent::Stream(event) => {
                if let Event::Snapshot { snapshot } = *event {
                    return (snapshot.pid.expect("it runs").into(), missing);
                }
            }
        }
    }
}

/// Waits until the CLI a pane shows has ended.
async fn next_exit(link: &kiln_app::terminal::remote::RemoteLink) {
    use kiln_app::terminal::remote::RemoteEvent;
    use kiln_protocol::terminal::TerminalAttachStreamEvent as Event;
    loop {
        let event = within("the exit", link.events.recv()).await.unwrap();
        if let RemoteEvent::Stream(event) = event
            && matches!(*event, Event::Exited { .. })
        {
            return;
        }
    }
}

/// Its server stopped with the app: the CLIs end with that server, and come back with the next.
#[tokio::test]
async fn a_terminal_threads_cli_comes_back_when_the_app_is_opened_again() {
    let home = tempfile::tempdir().unwrap();
    let launches = tempfile::tempdir().unwrap();
    stand_in_claude(home.path(), launches.path());
    let thread = ThreadId::new("t-inside");
    let open_app = async || {
        let options = local_options(home.path());
        let opening = launch(tokio::runtime::Handle::current(), options);
        let app = within("opening the app", opening).await.unwrap();
        let rx = app.backend.subscribe();
        let local = next(&rx, |update| {
            connected(update, "Local").filter(|e| e.terminal_threads.is_some())
        })
        .await;
        (app, rx, local)
    };
    let pane = |environment: &Environment| kiln_app::backend::TerminalRequest {
        environment_id: environment.id.clone(),
        thread_id: thread.clone(),
        terminal_id: kiln_protocol::terminal::AGENT_TERMINAL_ID.into(),
        cwd: String::new(),
        cols: 80,
        rows: 24,
    };
    // What follows `flag` in the arguments of the launch that has it, once there is one.
    let session = async |flag: &str| {
        within("the launch", async {
            loop {
                for n in 1..20 {
                    let dir = launches.path().join(n.to_string());
                    let args = std::fs::read_to_string(dir.join("args")).unwrap_or_default();
                    let mut after = args.split('\0').skip_while(|arg| *arg != flag);
                    if dir.join("ready").exists()
                        && !args.contains("stream-json")
                        && let Some(id) = after.nth(1)
                    {
                        return id.to_owned();
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
    };

    let (app, rx, local) = open_app().await;
    app.backend
        .execute(terminal_launch("t-inside", &local, claude()));
    let start_error = next(&rx, |u| match u {
        Update::CliLaunched { start_error, .. } => Some(start_error.clone()),
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        _ => None,
    })
    .await;
    assert_eq!(start_error, None);
    let link = app.backend.open_terminal(pane(&local)).unwrap();
    let (pid, _) = attached_pid(&link).await;
    let conversation = session("--session-id").await;
    // Claude keeps the conversation from its first prompt on.
    let project = home.path().join("claude/projects/-work");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join(format!("{conversation}.jsonl")), "{}\n").unwrap();
    within("quitting the app", app.shutdown()).await;
    drop((link, rx));

    let (app, _, local) = open_app().await;
    // A new subscriber hears of the threads known by now.
    let rx = app.backend.subscribe();
    thread_known(&rx, thread.as_str()).await;
    app.backend.execute(Command::LoadSurface {
        thread_id: thread.clone(),
    });
    let surface = next(&rx, |u| match u {
        Update::SurfaceLoaded { surface, .. } => Some(*surface),
        _ => None,
    })
    .await;
    assert_eq!(surface, Some(Surface::Terminal));
    let link = app.backend.open_terminal(pane(&local)).unwrap();
    assert_ne!(
        attached_pid(&link).await.0,
        pid,
        "a new CLI runs in the pane"
    );
    assert_eq!(session("--resume").await, conversation);
    assert_eq!(interactive_launches(launches.path(), 2).await, 2);
    within("quitting the app", app.shutdown()).await;
}

/// The server is a process of its own, and a turn that runs in it goes on
/// while no app is open.
#[tokio::test]
async fn a_turn_goes_on_in_a_separate_server_while_the_app_is_closed() {
    let home = tempfile::tempdir().unwrap();
    let launches = tempfile::tempdir().unwrap();
    stand_in_claude(home.path(), launches.path());
    let thread = ThreadId::new("t-separate");
    let _ends = separate::StopsServer(home.path());
    let open_app = async || {
        let mut options = local_options(home.path());
        options.separate = Some(separate::server(false));
        let opening = launch(tokio::runtime::Handle::current(), options);
        let app = within("opening the app", opening).await.unwrap();
        let rx = app.backend.subscribe();
        let local = next(&rx, |update| {
            connected(update, "Local").filter(|e| e.terminal_threads.is_some())
        })
        .await;
        (app, rx, local)
    };
    let pane = |environment: &Environment| kiln_app::backend::TerminalRequest {
        environment_id: environment.id.clone(),
        thread_id: thread.clone(),
        terminal_id: kiln_protocol::terminal::AGENT_TERMINAL_ID.into(),
        cwd: String::new(),
        cols: 80,
        rows: 24,
    };
    let status = async |app: &kiln_app::launch::Launch, expected: SessionStatus| {
        let rx = app.backend.subscribe();
        let shows = |shell: &ThreadShell| {
            (shell.id == thread && shell.session == Some(expected)).then_some(())
        };
        next(&rx, |u| match u {
            Update::ThreadUpserted(shell) => shows(shell),
            Update::Snapshot(known) => known.threads.iter().find_map(shows),
            _ => None,
        })
        .await;
    };

    let mut first_app = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "an_app_that_is_killed", "--ignored"])
        .env(KILLED_APP_HOME, home.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    within("the first app's server", async {
        while !kiln_server::runtime_state::read(home.path()).is_some_and(|state| state.port != 0) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let (app, rx, local) = open_app().await;
    app.backend
        .execute(terminal_launch(thread.as_str(), &local, claude()));
    next(&rx, |u| match u {
        Update::CliLaunched { start_error, .. } => {
            assert_eq!(*start_error, None);
            Some(())
        }
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        _ => None,
    })
    .await;
    let link = app.backend.open_terminal(pane(&local)).unwrap();
    let (pid, _) = attached_pid(&link).await;
    interactive_launches(launches.path(), 1).await;
    let prompt = serde_json::json!({"prompt": "work"});
    claude_hook(launches.path(), "UserPromptSubmit", prompt).await;
    status(&app, SessionStatus::Running).await;
    within("quitting the app", app.shutdown()).await;
    drop((link, rx));

    // The app that started the server crashes.
    first_app.kill().unwrap();
    first_app.wait().unwrap();

    let (app, _rx, local) = open_app().await;
    status(&app, SessionStatus::Running).await;
    let link = app.backend.open_terminal(pane(&local)).unwrap();
    assert_eq!(attached_pid(&link).await, (pid, false));
    within("quitting the app", app.shutdown()).await;
    drop(link);

    // It ends while no app is there to see it.
    let done = serde_json::json!({"last_assistant_message": "done"});
    claude_hook(launches.path(), "Stop", done).await;

    let (app, _rx, local) = open_app().await;
    status(&app, SessionStatus::Ready).await;
    let link = app.backend.open_terminal(pane(&local)).unwrap();
    assert_eq!(attached_pid(&link).await, (pid, false));
    assert_eq!(interactive_launches(launches.path(), 1).await, 1);
    within("quitting the app", app.shutdown()).await;
}

/// An update while the server runs: `replace` puts the app's files at the place of `program`'s anew.
/// The server goes on, and starts a chat thread's session and a Terminal thread's CLI.
async fn a_server_goes_on_when_its_files_are_replaced(
    program: std::path::PathBuf,
    replace: impl FnOnce(),
) {
    let home = tempfile::tempdir().unwrap();
    let launches = tempfile::tempdir().unwrap();
    stand_in_claude(home.path(), launches.path());
    let _ends = separate::StopsServer(home.path());
    let open_app = async || {
        let mut options = local_options(home.path());
        options.separate = Some(kiln_app::host::SeparateServer {
            program: program.clone(),
            ..separate::server(false)
        });
        let opening = launch(tokio::runtime::Handle::current(), options);
        let app = within("opening the app", opening).await.unwrap();
        let rx = app.backend.subscribe();
        let local = next(&rx, |update| {
            connected(update, "Local").filter(|e| e.terminal_threads.is_some())
        })
        .await;
        (app, rx, local)
    };
    let server = || kiln_server::runtime_state::read(home.path()).unwrap().pid;
    let (app, ..) = open_app().await;
    let before = server();
    within("quitting the app", app.shutdown()).await;

    replace();

    let (app, rx, local) = open_app().await;
    assert_eq!(server(), before);
    app.backend
        .execute(terminal_launch("t-terminal", &local, claude()));
    next(&rx, |u| match u {
        Update::CliLaunched { start_error, .. } => {
            assert_eq!(*start_error, None);
            Some(())
        }
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        _ => None,
    })
    .await;
    interactive_launches(launches.path(), 1).await;
    let mut chat = terminal_launch("t-chat", &local, claude());
    if let Command::LaunchThread { surface, .. } = &mut chat {
        *surface = Surface::Chat;
    }
    app.backend.execute(chat);
    // A probe of the CLI has no session.
    let session = |dir: std::path::PathBuf| {
        let args = std::fs::read_to_string(dir.join("args")).unwrap_or_default();
        args.contains("stream-json") && args.split('\0').any(|arg| arg == "--session-id")
    };
    within("the chat thread's session", async {
        while !(1..20).any(|n: u32| session(launches.path().join(n.to_string()))) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert_eq!(server(), before);
    within("quitting the app", app.shutdown()).await;
}

#[tokio::test]
async fn replacing_the_apps_files_does_not_disturb_the_server_that_runs_from_them() {
    let installed = tempfile::tempdir().unwrap();
    let folder = installed.path().join("app");
    let program = folder.join("kiln-server");
    let install = || {
        std::fs::create_dir(&folder).unwrap();
        std::fs::copy(separate::server(false).program, &program).unwrap();
    };
    install();
    a_server_goes_on_when_its_files_are_replaced(program.clone(), || {
        std::fs::remove_dir_all(&folder).unwrap();
        install();
    })
    .await;
}

/// The same with the real bundle and its installer, into a temporary folder.
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "needs the release build (scripts/bundle-macos.sh)"]
async fn installing_kiln_app_again_does_not_disturb_the_server_that_runs_from_it() {
    let installed = tempfile::tempdir().unwrap();
    let install = || {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/bundle-macos.sh");
        let done = std::process::Command::new(script)
            .args(["--skip-build", "--install-dir"])
            .arg(installed.path())
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    };
    install();
    let program = installed.path().join("Kiln.app/Contents/MacOS/kiln-server");
    a_server_goes_on_when_its_files_are_replaced(program, install).await;
}

/// `--stop-server-on-quit`.
#[tokio::test]
async fn an_app_that_stops_its_separate_server_leaves_no_cli_behind() {
    let home = tempfile::tempdir().unwrap();
    let launches = tempfile::tempdir().unwrap();
    stand_in_claude(home.path(), launches.path());
    let _ends = separate::StopsServer(home.path());
    let options = local_options(home.path());
    let opening = launch(tokio::runtime::Handle::current(), options);
    let app = within("opening the app", opening).await.unwrap();
    let rx = app.backend.subscribe();
    let local = next(&rx, |update| {
        connected(update, "Local").filter(|e| e.terminal_threads.is_some())
    })
    .await;
    app.backend
        .execute(terminal_launch("t-ends", &local, claude()));
    next(&rx, |u| match u {
        Update::CliLaunched { start_error, .. } => {
            assert_eq!(*start_error, None);
            Some(())
        }
        Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
        _ => None,
    })
    .await;
    interactive_launches(launches.path(), 1).await;
    let prompt = serde_json::json!({"prompt": "work"});
    claude_hook(launches.path(), "UserPromptSubmit", prompt).await;

    within("quitting the app", app.shutdown()).await;

    assert_eq!(kiln_server::home_lock::in_use(home.path()).unwrap(), None);
    for launched in std::fs::read_dir(launches.path()).unwrap() {
        let Ok(pid) = std::fs::read_to_string(launched.unwrap().path().join("ready")) else {
            continue;
        };
        let found = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap()
            .stdout;
        let found = String::from_utf8(found).unwrap();
        assert!(
            found.is_empty() || found.starts_with('Z'),
            "{pid} runs: {found}"
        );
    }
}

const KILLED_APP_HOME: &str = "KILN_TEST_KILLED_APP_HOME";

/// Not a test: an app in a process of its own, for
/// `a_turn_goes_on_in_a_separate_server_while_the_app_is_closed` to `kill -9`.
#[tokio::test]
#[ignore = "run by another test"]
async fn an_app_that_is_killed() {
    let Some(home) = std::env::var_os(KILLED_APP_HOME) else {
        return;
    };
    let mut options = local_options(std::path::Path::new(&home));
    options.separate = Some(separate::server(false));
    let _app = launch(tokio::runtime::Handle::current(), options)
        .await
        .unwrap();
    // Should the other test fail before it kills this.
    tokio::time::sleep(Duration::from_secs(60)).await;
}

/// Reports `event` to the server as the one interactive stand-in CLI would.
async fn claude_hook(launches: &std::path::Path, event: &str, extra: serde_json::Value) {
    let read = |dir: &std::path::Path, name: &str| std::fs::read_to_string(dir.join(name));
    let (settings, session) = within("the CLI", async {
        loop {
            for n in 1..20 {
                let dir = launches.join(n.to_string());
                let args = read(&dir, "args").unwrap_or_default();
                let mut session = args.split('\0').skip_while(|arg| *arg != "--session-id");
                if dir.join("ready").exists()
                    && !args.contains("stream-json")
                    && let Some(session) = session.nth(1)
                {
                    return (read(&dir, "file--settings").unwrap(), session.to_owned());
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
    let hook = &settings["hooks"][event][0]["hooks"][0];
    let mut payload = serde_json::json!({
        "hook_event_name": event, "session_id": session, "prompt_id": "p1",
    });
    let fields = payload.as_object_mut().unwrap();
    fields.extend(extra.as_object().unwrap().clone());
    let answer = reqwest::Client::new()
        .post(hook["url"].as_str().unwrap())
        .header(
            "Authorization",
            hook["headers"]["Authorization"].as_str().unwrap(),
        )
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 204);
}

/// The app beside a `kiln-server` that the user started, and a second machine.
#[tokio::test]
async fn a_terminal_threads_cli_is_still_there_when_the_app_is_opened_again() {
    let (local_home, remote_home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let launches = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    stand_in_claude(local_home.path(), launches[0].path());
    stand_in_claude(remote_home.path(), launches[1].path());
    let local_server = serve(local_home.path(), "This Mac").await;
    let remote_server = serve(remote_home.path(), "Build box").await;
    let code = issue_pairing_credential(remote_home.path(), PairingOptions::default())
        .unwrap()
        .credential;
    let open_app = || {
        let mut options = local_options(local_home.path());
        options.port = local_server.local_addr().port();
        launch(tokio::runtime::Handle::current(), options)
    };
    let request = |environment: &Environment, thread: &str| kiln_app::backend::TerminalRequest {
        environment_id: environment.id.clone(),
        thread_id: ThreadId::new(thread),
        terminal_id: kiln_protocol::terminal::AGENT_TERMINAL_ID.into(),
        cwd: String::new(),
        cols: 80,
        rows: 24,
    };
    let threads = ["t-local", "t-remote"];

    let app = within("opening the app", open_app()).await.unwrap();
    let rx = app.backend.subscribe();
    app.backend.execute(Command::AddEnvironment {
        target: remote_server.local_addr().to_string(),
        code: Some(code),
    });
    let machines = both_machines(&rx).await;
    let mut pids = Vec::new();
    for (machine, thread) in machines.iter().zip(threads) {
        // The pane opens with the thread, before there is a CLI to attach to.
        let link = app.backend.open_terminal(request(machine, thread)).unwrap();
        let first = within("asking for the terminal", link.events.recv()).await;
        assert!(matches!(
            first.unwrap(),
            kiln_app::terminal::remote::RemoteEvent::Missing
        ));
        app.backend
            .execute(terminal_launch(thread, machine, claude()));
        let start_error = next(&rx, |u| match u {
            Update::CliLaunched {
                thread_id,
                start_error,
            } if thread_id.as_str() == thread => Some(start_error.clone()),
            Update::LaunchFailed { message, .. } => panic!("launch refused: {message}"),
            _ => None,
        })
        .await;
        assert_eq!(start_error, None);
        pids.push(attached_pid(&link).await.0);
    }
    within("closing the app", app.shutdown()).await;
    drop(rx);

    let app = within("opening the app again", open_app()).await.unwrap();
    let rx = app.backend.subscribe();
    let machines = both_machines(&rx).await;
    for ((machine, thread), pid) in machines.iter().zip(threads).zip(pids) {
        // A new subscriber hears of the threads known by now.
        let rx = app.backend.subscribe();
        thread_known(&rx, thread).await;
        app.backend.execute(Command::LoadSurface {
            thread_id: ThreadId::new(thread),
        });
        let surface = next(&rx, |u| match u {
            Update::SurfaceLoaded { thread_id, surface } if thread_id.as_str() == thread => {
                Some(*surface)
            }
            _ => None,
        })
        .await;
        assert_eq!(surface, Some(Surface::Terminal));
        let link = app.backend.open_terminal(request(machine, thread)).unwrap();
        assert_eq!(attached_pid(&link).await, (pid, false));
    }
    for launches in &launches {
        assert_eq!(interactive_launches(launches.path(), 1).await, 1);
    }

    // One that ended is started again, and only once.
    let link = app
        .backend
        .open_terminal(request(&machines[1], "t-remote"))
        .unwrap();
    let (pid, _) = attached_pid(&link).await;
    let kill = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    assert!(kill.unwrap().success());
    next_exit(&link).await;
    for launches_now in [2, 2] {
        app.backend.execute(Command::ResumeCli {
            thread_id: ThreadId::new("t-remote"),
        });
        let error = next(&rx, |u| match u {
            Update::CliResumed { thread_id, error } if thread_id.as_str() == "t-remote" => {
                Some(error.clone())
            }
            _ => None,
        })
        .await;
        assert_eq!(error, None);
        let launched = interactive_launches(launches[1].path(), launches_now).await;
        assert_eq!(launched, launches_now);
    }
    assert_ne!(attached_pid(&link).await.0, pid);
    assert_eq!(interactive_launches(launches[1].path(), 2).await, 2);

    // What the server refuses is said in its own words.
    let codex = ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex");
    app.backend
        .execute(terminal_launch("t-codex", &machines[0], codex));
    let refusal = next(&rx, |u| match u {
        Update::LaunchFailed { message, .. } => Some(message.clone()),
        _ => None,
    })
    .await;
    assert_eq!(
        refusal,
        "Terminal threads are not available for this provider."
    );

    within("closing the app", app.shutdown()).await;
    within("stopping the servers", async {
        tokio::join!(local_server.shutdown(), remote_server.shutdown())
    })
    .await;
}

//! What a late subscriber is sent, seen through the hub's channels.

use chrono::{TimeZone, Utc};

use super::super::Hub;
use super::{KINDS, Kind, PER_ENVIRONMENT};
use crate::model::editor::EditorConfig;
use crate::model::providers::ProviderSettings;
use crate::model::*;

type Receiver = async_channel::Receiver<Update>;

fn env_id(id: &str) -> EnvironmentId {
    EnvironmentId::new(id)
}

/// Everything waiting for a subscriber, as text ([`Update`] has no equality).
fn received(rx: &Receiver) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|update| format!("{update:?}"))
        .collect()
}

fn text(updates: &[Update]) -> Vec<String> {
    updates.iter().map(|u| format!("{u:?}")).collect()
}

/// A hub whose watchers for these environments have started.
fn hub_admitting(environments: &[&str]) -> Hub {
    let mut hub = Hub::default();
    for id in environments {
        hub.retained.admit(env_id(id));
    }
    hub
}

/// Subscribes and takes the snapshot, which has to come first; the rest is still waiting.
fn subscribe(hub: &mut Hub) -> (Snapshot, Receiver) {
    let rx = hub.subscribe();
    match rx.try_recv() {
        Ok(Update::Snapshot(snapshot)) => (snapshot, rx),
        other => panic!("the first update is the snapshot, not {other:?}"),
    }
}

/// An update of a retained kind; a different `value` makes a different one. A kind without a
/// case here does not compile.
fn sample(kind: Kind, environment: &str, value: u16) -> Update {
    let environment_id = env_id(environment);
    let word = value.to_string();
    let on = value % 2 == 1;
    match kind {
        Kind::NetworkAccess => Update::NetworkAccessChanged(Box::new(NetworkAccess {
            hosting: network::Hosting::Attached,
            started_by_app: false,
            stops_on_quit: false,
            port: value,
            remote_access: false,
            switching: false,
            notice: None,
            addresses: Vec::new(),
            devices: Vec::new(),
            pending: Vec::new(),
            devices_error: None,
            tailscale: None,
            server: Default::default(),
        })),
        Kind::LinkedEnvironments => Update::LinkedEnvironmentsSetting(on),
        Kind::LimitRecovery => Update::LimitRecoverySettings(LimitRecoverySettings {
            auto_resume: on,
            snooze: false,
        }),
        Kind::Worktrunk => Update::WorktrunkSetting(on),
        Kind::TextGeneration => Update::TextGenerationSettings(Some(TextGenerationSettings {
            selection: ModelSelection::new(ProviderKind::ClaudeAgent, word),
            catalog: Catalog::default(),
            environment: environment_id,
        })),
        Kind::AccessRequests => Update::AccessRequestsChanged(AccessRequests {
            settled: vec![word],
            ..AccessRequests::default()
        }),
        Kind::EditorConfig => Update::EditorConfig {
            environment_id,
            config: EditorConfig {
                installed: vec![
                    serde_json::from_value(["zed", "vscode"][usize::from(on)].into()).unwrap(),
                ],
                targets: Vec::new(),
            },
        },
        Kind::ProviderSettings => Update::ProviderSettings {
            environment_id,
            settings: ProviderSettings {
                providers: vec![word.into()],
                ..ProviderSettings::default()
            },
        },
        Kind::MachineAccess => Update::MachineAccess {
            environment_id,
            access: EnvironmentAccess {
                scopes: Some(vec![word]),
                ..EnvironmentAccess::default()
            },
        },
        Kind::ScheduledTasks => Update::ScheduledTasksChanged {
            environment_id,
            tasks: EnvironmentTasks {
                loaded: true,
                time_zone: Some(word),
                ..EnvironmentTasks::default()
            },
        },
    }
}

#[test]
fn a_late_subscriber_receives_the_latest_value_of_every_retained_kind() {
    for kind in KINDS {
        let mut hub = hub_admitting(&["box"]);
        let latest = sample(*kind, "box", 2);
        hub.broadcast(sample(*kind, "box", 1));
        hub.broadcast(latest.clone());

        let (_, late) = subscribe(&mut hub);
        assert_eq!(received(&late), text(&[latest]), "{kind:?}");
    }
}

#[test]
fn publishing_the_held_value_again_sends_nothing_and_a_changed_one_is_sent() {
    for kind in KINDS {
        let mut hub = hub_admitting(&["box"]);
        hub.broadcast(sample(*kind, "box", 1));
        let (_, current) = subscribe(&mut hub);
        received(&current);

        hub.broadcast(sample(*kind, "box", 1));
        assert_eq!(received(&current), Vec::<String>::new(), "{kind:?}");
        hub.broadcast(sample(*kind, "box", 2));
        assert_eq!(
            received(&current),
            text(&[sample(*kind, "box", 2)]),
            "{kind:?}"
        );
    }
}

#[test]
fn reasserting_the_held_value_sends_it() {
    for kind in KINDS {
        let mut hub = hub_admitting(&["box"]);
        hub.broadcast(sample(*kind, "box", 1));
        let (_, current) = subscribe(&mut hub);
        received(&current);

        hub.reassert(sample(*kind, "box", 1));
        assert_eq!(
            received(&current),
            text(&[sample(*kind, "box", 1)]),
            "{kind:?}"
        );
        hub.reassert(sample(*kind, "box", 2));
        let (_, late) = subscribe(&mut hub);
        assert_eq!(
            received(&late),
            text(&[sample(*kind, "box", 2)]),
            "a reasserted value is held: {kind:?}"
        );
    }
}

#[test]
fn each_environment_is_compared_with_its_own_value() {
    for kind in PER_ENVIRONMENT {
        let mut hub = hub_admitting(&["one", "two"]);
        let (_, current) = subscribe(&mut hub);
        hub.broadcast(sample(kind, "one", 1));
        hub.broadcast(sample(kind, "two", 1));
        assert_eq!(received(&current).len(), 2, "{kind:?}");
    }
}

#[test]
fn snapshot_entities_are_forwarded_even_when_unchanged() {
    let mut hub = hub_admitting(&["box"]);
    fill(&mut hub, "box");
    let (_, current) = subscribe(&mut hub);
    received(&current);
    let again = [
        environment("box"),
        Update::ProjectUpserted(project("box")),
        Update::ThreadUpserted(thread("box", "live")),
        Update::ProvidersUpdated {
            environment_id: env_id("box"),
            catalog: Catalog::default(),
        },
    ];
    for update in &again {
        hub.broadcast(update.clone());
    }
    assert_eq!(received(&current), text(&again));
}

#[test]
fn retained_kinds_do_not_replace_each_other() {
    let mut hub = hub_admitting(&["box"]);
    let mut expected = Vec::new();
    for kind in KINDS {
        let update = sample(*kind, "box", 1);
        hub.broadcast(update.clone());
        expected.push(update);
    }
    let (_, late) = subscribe(&mut hub);
    assert_eq!(received(&late), text(&expected));
}

#[test]
fn text_generation_becoming_unavailable_replaces_the_earlier_settings() {
    let mut hub = hub_admitting(&["box"]);
    hub.broadcast(sample(Kind::TextGeneration, "box", 1));
    hub.broadcast(Update::TextGenerationSettings(None));
    let (_, late) = subscribe(&mut hub);
    assert_eq!(
        received(&late),
        text(&[Update::TextGenerationSettings(None)])
    );
}

#[test]
fn one_off_updates_reach_current_subscribers_and_are_not_replayed() {
    let mut hub = hub_admitting(&["box"]);
    let (_, current) = subscribe(&mut hub);
    let one_offs = [
        Update::ActionFailed {
            message: "refused".into(),
        },
        Update::LinksLoaded(Vec::new()),
        Update::MachinesDiscovered(Vec::new()),
        Update::TranscriptLoaded {
            thread_id: ThreadId::new("t"),
            items: Vec::new(),
        },
    ];
    for update in one_offs.iter().chain(&one_offs) {
        hub.broadcast(update.clone());
    }
    assert_eq!(
        received(&current),
        [text(&one_offs), text(&one_offs)].concat()
    );

    let (snapshot, late) = subscribe(&mut hub);
    assert_eq!(received(&late), Vec::<String>::new());
    assert!(snapshot.transcripts.is_empty());
}

// ---- environments ------------------------------------------------------------------------

fn environment(id: &str) -> Update {
    Update::EnvironmentUpserted(Environment {
        id: env_id(id),
        label: id.into(),
        kind: EnvironmentKind::Remote,
        connection: ConnectionState::Connected,
        scratch_root: None,
        pull_request_watch: false,
        pull_request_checks: false,
        telegram: false,
        terminal_threads: None,
        scheduled_tasks: Default::default(),
    })
}

fn project(environment: &str) -> Project {
    Project {
        id: ProjectId::new(format!("{environment}-project")),
        environment_id: env_id(environment),
        name: "app".into(),
        workspace_root: "/app".into(),
        archived: false,
        repository_key: None,
        repository_name: None,
        repository_at_root: false,
        default_workspace: None,
        pinned: false,
        settings: Default::default(),
    }
}

fn thread(environment: &str, name: &str) -> ThreadShell {
    let now = Utc.timestamp_opt(1_790_000_000, 0).unwrap();
    ThreadShell {
        id: ThreadId::new(format!("{environment}-{name}")),
        project_id: project(environment).id,
        title: name.into(),
        session: None,
        has_pending_approval: false,
        last_error: None,
        created_at: now,
        updated_at: now,
        branch: None,
        worktree_path: None,
        model: ModelSelection::new(ProviderKind::ClaudeAgent, "haiku"),
        runtime_mode: RuntimeMode::FullAccess,
        archived: false,
        activity: Default::default(),
        pull_requests: Default::default(),
        issues: Default::default(),
        lineage: Default::default(),
    }
}

/// An environment with a project, a live thread, an archived thread, a catalog and every
/// per-environment value.
fn fill(hub: &mut Hub, id: &str) {
    hub.broadcast(environment(id));
    hub.broadcast(Update::InitialProjects {
        environment_id: env_id(id),
        projects: vec![project(id)],
    });
    hub.broadcast(Update::ThreadUpserted(thread(id, "live")));
    hub.broadcast(Update::ThreadUpserted(thread(id, "old")));
    hub.broadcast(Update::ThreadRemoved(thread(id, "old").id));
    hub.broadcast(Update::ProvidersUpdated {
        environment_id: env_id(id),
        catalog: Catalog::default(),
    });
    for kind in PER_ENVIRONMENT {
        hub.broadcast(sample(kind, id, 1));
    }
}

#[test]
fn removing_an_environment_forgets_everything_held_for_it_and_nothing_else() {
    let mut hub = hub_admitting(&["gone", "kept"]);
    fill(&mut hub, "gone");
    fill(&mut hub, "kept");
    hub.broadcast(sample(Kind::AccessRequests, "kept", 1));

    hub.broadcast(Update::EnvironmentRemoved(env_id("gone")));

    let (snapshot, late) = subscribe(&mut hub);
    let mut only_kept = hub_admitting(&["kept"]);
    fill(&mut only_kept, "kept");
    only_kept.broadcast(sample(Kind::AccessRequests, "kept", 1));
    let (expected, expected_rx) = subscribe(&mut only_kept);
    assert_eq!(format!("{snapshot:?}"), format!("{expected:?}"));
    assert_eq!(snapshot.threads, [thread("kept", "live")]);
    let values = received(&late);
    assert_eq!(values, received(&expected_rx));
    assert_eq!(values.len(), PER_ENVIRONMENT.len() + 1);

    let held = |id: &str| {
        let retained = &hub.retained;
        (
            retained.environment(&env_id(id)).is_some(),
            retained.project(&project(id).id).is_some(),
            retained.thread(&thread(id, "live").id).is_some(),
            retained.archived_thread(&thread(id, "old").id).is_some(),
            retained.snapshot.project_lists.contains(&env_id(id)),
        )
    };
    assert_eq!(held("gone"), (false, false, false, false, false));
    assert_eq!(held("kept"), (true, true, true, true, true));
}

#[test]
fn an_archived_thread_still_belongs_to_its_environment() {
    let mut hub = hub_admitting(&["box"]);
    fill(&mut hub, "box");
    for name in ["live", "old"] {
        let id = thread("box", name).id;
        assert_eq!(hub.thread_env.get(&id), Some(&env_id("box")), "{name}");
    }
    hub.broadcast(Update::EnvironmentRemoved(env_id("box")));
    assert!(hub.thread_env.is_empty());
}

/// A thread of a project the hub was never told about.
fn stray(environment: &str) -> ThreadShell {
    ThreadShell {
        project_id: ProjectId::new("unheard-of"),
        ..thread(environment, "stray")
    }
}

#[test]
fn a_thread_whose_project_is_not_held_is_forwarded_and_forgotten_with_its_environment() {
    let mut hub = hub_admitting(&["box"]);
    let (_, current) = subscribe(&mut hub);
    let update = Update::ThreadUpserted(stray("box"));
    hub.broadcast_from(&env_id("box"), update.clone());
    // Failure reporting sends it again.
    hub.broadcast(update.clone());
    assert_eq!(received(&current), text(&[update.clone(), update.clone()]));
    let (snapshot, _) = subscribe(&mut hub);
    assert_eq!(snapshot.threads, [stray("box")]);

    hub.broadcast(Update::EnvironmentRemoved(env_id("box")));
    received(&current);
    hub.broadcast_from(&env_id("box"), update.clone());
    hub.broadcast(update);
    assert_eq!(received(&current), Vec::<String>::new());
    let (snapshot, _) = subscribe(&mut hub);
    assert!(snapshot.threads.is_empty());
}

// ---- admission ---------------------------------------------------------------------------

/// Every update that is kept and names `id`, for an environment that [`fill`] filled.
fn naming(id: &str) -> Vec<Update> {
    let mut updates = vec![
        environment(id),
        Update::InitialProjects {
            environment_id: env_id(id),
            projects: vec![project(id)],
        },
        Update::ProjectUpserted(project(id)),
        Update::ThreadUpserted(thread(id, "live")),
        Update::ProvidersUpdated {
            environment_id: env_id(id),
            catalog: Catalog::default(),
        },
    ];
    updates.extend(PER_ENVIRONMENT.map(|kind| sample(kind, id, 1)));
    updates
}

#[test]
fn a_value_that_arrives_after_removal_is_neither_sent_nor_replayed() {
    let mut hub = hub_admitting(&["box"]);
    fill(&mut hub, "box");
    hub.broadcast(Update::EnvironmentRemoved(env_id("box")));
    let (_, current) = subscribe(&mut hub);

    for update in naming("box") {
        hub.broadcast(update);
    }

    assert_eq!(received(&current), Vec::<String>::new());
    let (snapshot, late) = subscribe(&mut hub);
    assert_eq!(
        format!("{snapshot:?}"),
        format!("{:?}", Snapshot::default())
    );
    assert_eq!(received(&late), Vec::<String>::new());
    assert!(hub.thread_env.is_empty());
}

#[test]
fn a_reasserted_value_of_a_removed_environment_is_neither_sent_nor_replayed() {
    let mut hub = hub_admitting(&["box"]);
    fill(&mut hub, "box");
    hub.broadcast(Update::EnvironmentRemoved(env_id("box")));
    let (_, current) = subscribe(&mut hub);

    for kind in PER_ENVIRONMENT {
        hub.reassert(sample(kind, "box", 1));
    }

    assert_eq!(received(&current), Vec::<String>::new());
    let (_, late) = subscribe(&mut hub);
    assert_eq!(received(&late), Vec::<String>::new());
}

#[test]
fn an_environment_added_again_starts_empty_and_is_sent_values_equal_to_the_old_ones() {
    let mut hub = hub_admitting(&["box"]);
    fill(&mut hub, "box");
    hub.broadcast(Update::EnvironmentRemoved(env_id("box")));
    hub.retained.admit(env_id("box"));

    let (snapshot, current) = subscribe(&mut hub);
    assert_eq!(
        format!("{snapshot:?}"),
        format!("{:?}", Snapshot::default())
    );
    assert_eq!(received(&current), Vec::<String>::new());

    for update in naming("box") {
        hub.broadcast(update);
    }
    assert_eq!(received(&current), text(&naming("box")));
    assert_eq!(
        hub.thread_env.get(&thread("box", "live").id),
        Some(&env_id("box"))
    );
}

#[test]
fn scheduled_tasks_published_before_the_environments_first_update_are_kept() {
    let mut hub = hub_admitting(&["box"]);
    let (_, current) = subscribe(&mut hub);
    let tasks = sample(Kind::ScheduledTasks, "box", 1);
    hub.broadcast(tasks.clone());
    assert_eq!(received(&current), text(std::slice::from_ref(&tasks)));
    let (_, late) = subscribe(&mut hub);
    assert_eq!(received(&late), text(&[tasks]));
}

#[test]
fn this_computers_server_values_need_no_admission() {
    let mut hub = Hub::default();
    let (_, current) = subscribe(&mut hub);
    let local: Vec<Update> = KINDS
        .iter()
        .filter(|kind| !PER_ENVIRONMENT.contains(kind))
        .map(|kind| sample(*kind, "box", 1))
        .collect();
    for update in &local {
        hub.broadcast(update.clone());
    }
    assert_eq!(received(&current), text(&local));
    let (_, late) = subscribe(&mut hub);
    assert_eq!(received(&late), text(&local));
}

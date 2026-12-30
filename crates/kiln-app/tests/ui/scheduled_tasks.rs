//! The Scheduled tasks page with two environments: which one a task is created on, and that every
//! action goes to the one that owns the task.

use super::*;
use gpui_kit::test::TestQueryExt as _;
use gpui_kit::{Role, Window};
use kiln_app::model::catalog::Catalog;
use kiln_app::model::scheduled::{EnvironmentTasks, TaskSchedule, TaskWorkspace};
use kiln_app::model::{
    ConnectionState, Environment, EnvironmentAccess, EnvironmentId, EnvironmentKind, LastRun,
    ModelSelection, Project, ProjectId, ProviderKind, ScheduledTask, Snapshot, TaskSupport,
    ThreadMode,
};
use serde_json::json;

const FULL: TaskSupport = TaskSupport {
    once: true,
    thread_modes: true,
};

fn computer(id: &str, label: &str, kind: EnvironmentKind) -> Environment {
    Environment {
        label: label.into(),
        scheduled_tasks: FULL,
        ..environment(id, kind)
    }
}

fn laptop() -> Environment {
    computer("laptop", "Laptop", EnvironmentKind::Local)
}

fn devbox() -> Environment {
    computer("devbox", "Devbox", EnvironmentKind::Remote)
}

fn project(environment: &str, id: &str, name: &str) -> Project {
    Project {
        id: ProjectId::new(id),
        environment_id: EnvironmentId::new(environment),
        name: name.into(),
        ..kiln_app::demo::demo_snapshot(Utc::now()).projects[0].clone()
    }
}

fn catalog(instance: &str, model: &str) -> Catalog {
    Catalog::from_wire(&[json!({
        "instanceId": instance, "driver": instance, "status": "ready",
        "models": [{"slug": model, "name": model, "isDefault": true}],
    })])
}

/// The same id on both machines.
fn nightly(title: &str, project: &str) -> ScheduledTask {
    ScheduledTask {
        id: "nightly".into(),
        title: title.into(),
        prompt: "Look.".into(),
        enabled: true,
        schedule: TaskSchedule::Interval { every_ms: 900_000 },
        project_id: ProjectId::new(project),
        thread_id: None,
        thread_mode: ThreadMode::NewThread,
        workspace: TaskWorkspace::Root,
        model: ModelSelection::new(ProviderKind::ClaudeAgent, "opus"),
        model_wire: json!({"instanceId": "claudeAgent", "model": "opus"}),
        runtime_mode: "full-access".into(),
        interaction_mode: "default".into(),
        last_run: LastRun::Never,
        last_run_error: None,
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        blocked_by_policy: None,
    }
}

struct Page {
    workspace: Entity<Workspace>,
    window: WindowHandle<Root>,
    commands: Rc<RefCell<Vec<Command>>>,
    updates: async_channel::Sender<Update>,
}

impl Page {
    /// The page open on a laptop running Codex and a devbox running Claude.
    fn open(cx: &mut TestAppContext) -> Page {
        let (window, workspace, commands, _, pushed) = open_sized(cx, size(px(1200.), px(1400.)));
        let updates = pushed.borrow().clone().unwrap();
        let page = Page {
            workspace: workspace.clone(),
            window,
            commands,
            updates,
        };
        let (here, there) = (EnvironmentId::new("laptop"), EnvironmentId::new("devbox"));
        page.push(
            cx,
            Update::Snapshot(Snapshot {
                environments: vec![laptop(), devbox()],
                project_lists: vec![here.clone(), there.clone()],
                projects: vec![
                    project("laptop", "p-notes", "Notes"),
                    project("devbox", "p-api", "Api"),
                ],
                catalogs: vec![
                    (here, catalog("codex", "gpt")),
                    (there, catalog("claudeAgent", "opus")),
                ],
                ..Snapshot::default()
            }),
        );
        for (id, title, project) in [
            ("laptop", "Tidy notes", "p-notes"),
            ("devbox", "Update packages", "p-api"),
        ] {
            page.tasks(cx, id, vec![nightly(title, project)]);
        }
        step_in(cx, window, &|window, cx| {
            workspace.update(cx, |ws, cx| ws.open_scheduled_tasks(window, cx));
        });
        page.commands.borrow_mut().clear();
        page
    }

    fn push(&self, cx: &mut TestAppContext, update: Update) {
        self.updates.try_send(update).unwrap();
        cx.run_until_parked();
    }

    fn tasks(&self, cx: &mut TestAppContext, environment: &str, tasks: Vec<ScheduledTask>) {
        let tasks = EnvironmentTasks {
            loaded: true,
            tasks,
            time_zone: None,
            error: None,
        };
        self.push(
            cx,
            Update::ScheduledTasksChanged {
                environment_id: EnvironmentId::new(environment),
                tasks,
            },
        );
    }

    fn scopes(&self, cx: &mut TestAppContext, environment: &str, scopes: &[&str]) {
        self.push(
            cx,
            Update::MachineAccess {
                environment_id: EnvironmentId::new(environment),
                access: EnvironmentAccess {
                    scopes: Some(scopes.iter().map(|s| (*s).to_owned()).collect()),
                    ..Default::default()
                },
            },
        );
    }

    fn step(&self, cx: &mut TestAppContext, f: &dyn Fn(&mut Window, &mut gpui_kit::App)) {
        step_in(cx, self.window, &|window, cx| {
            window.render_frame(cx);
            f(window, cx);
        });
        cx.run_until_parked();
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        self.step(cx, &|window, cx| window.click(id, cx));
    }

    /// Opens the menu of the button `button` and picks `item`.
    fn pick(&self, cx: &mut TestAppContext, button: &'static str, item: &str) {
        self.click(cx, button);
        self.step(cx, &|window, cx| {
            click_workspace_menu_item(window, item, cx)
        });
    }

    fn type_in(&self, cx: &mut TestAppContext, text: &str) {
        self.step(cx, &|window, cx| window.input(text, cx));
    }

    /// Whether an element with this accessible name is on the page.
    fn named(&self, cx: &mut TestAppContext, label: &str) -> bool {
        let found = std::cell::Cell::new(false);
        self.step(cx, &|window, _| {
            found.set(!window.find_all_by_label(label).is_empty())
        });
        found.get()
    }

    fn says(&self, cx: &mut TestAppContext, text: &str) -> bool {
        let found = std::cell::Cell::new(false);
        self.step(cx, &|window, _| {
            found.set(
                gpui_kit::base::test_support::texts(window)
                    .iter()
                    .any(|entry| entry.text().contains(text)),
            )
        });
        found.get()
    }

    /// New task with its name typed (the form focuses it).
    fn start_task(&self, cx: &mut TestAppContext) {
        self.click(cx, "scheduled-new");
        self.type_in(cx, "Triage");
    }

    fn type_prompt(&self, cx: &mut TestAppContext) {
        self.step(cx, &|window, cx| click_label(window, "Prompt", cx));
        self.type_in(cx, "Sort the issues.");
    }

    fn sent(&self) -> Vec<Command> {
        self.commands.borrow_mut().drain(..).collect()
    }

    /// The one save that was sent: where to, and its input.
    fn saved(&self) -> (String, serde_json::Value) {
        match self.sent().as_slice() {
            [
                Command::SaveScheduledTask {
                    environment_id,
                    input,
                    ..
                },
            ] => (environment_id.as_str().to_owned(), input.clone()),
            other => panic!("expected one save, got {other:?}"),
        }
    }
}

#[gpui_kit::test]
fn a_new_task_starts_here_and_can_be_moved_to_another_environment(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start_task(cx);
    page.type_prompt(cx);
    page.step(cx, &|window, _| {
        let picker = window.find_by_label("Runs on Laptop");
        assert_eq!(picker.role(), Some(Role::Button));
    });
    page.click(cx, "task-save");
    let (environment, input) = page.saved();
    assert_eq!(environment, "laptop");
    assert_eq!(input["projectId"], "p-notes");
    assert_eq!(input["modelSelection"]["model"], "gpt");
    // It failed there; the form stays, and moves to the devbox.
    page.push(
        cx,
        Update::ScheduledTaskActionDone {
            action: kiln_app::model::TaskAction::Save(1),
            result: Err("no".into()),
        },
    );

    page.click(cx, "task-kind-interval");
    page.pick(cx, "task-destination", "One thread, fresh session each run");
    page.pick(cx, "task-environment", "Devbox");
    assert!(page.named(cx, "Runs on Devbox"));
    // The menus list what the devbox has.
    page.click(cx, "task-project");
    assert!(page.named(cx, "Api") && !page.named(cx, "Notes"));
    page.step(cx, &|window, cx| window.press("escape", cx));
    page.click(cx, "task-model");
    assert!(page.named(cx, "opus") && !page.named(cx, "gpt"));
    page.step(cx, &|window, cx| window.press("escape", cx));

    page.click(cx, "task-save");
    let (environment, input) = page.saved();
    assert_eq!(environment, "devbox");
    assert_eq!(input["title"], "Triage");
    assert_eq!(input["prompt"], "Sort the issues.");
    assert_eq!(
        input["schedule"],
        json!({"type": "interval", "everyMs": 900_000})
    );
    assert_eq!(input["enabled"], true);
    assert_eq!(input["projectId"], "p-api");
    assert_eq!(
        input["modelSelection"],
        json!({"instanceId": "claudeAgent", "model": "opus"})
    );
    assert_eq!(input["threadMode"], "new_thread");
}

#[gpui_kit::test]
fn switching_clears_the_old_checkout_path(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start_task(cx);
    page.type_prompt(cx);
    page.pick(cx, "task-workspace", "Use a specific checkout");
    page.step(cx, &|window, cx| click_label(window, "Checkout path", cx));
    page.type_in(cx, "/laptop/tree");
    page.pick(cx, "task-environment", "Devbox");
    assert!(!page.says(cx, "/laptop/tree"));
    page.click(cx, "task-save");
    assert!(page.sent().is_empty());
    assert!(page.says(cx, "Enter the path of the checkout to run in."));
}

#[gpui_kit::test]
fn the_picker_works_from_the_keyboard(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start_task(cx);
    // The picker is the tab stop before the name.
    for key in ["shift-tab", "enter", "down", "down", "enter"] {
        page.step(cx, &|window, cx| window.press(key, cx));
    }
    assert!(page.named(cx, "Runs on Devbox"));
}

#[gpui_kit::test]
fn tasks_are_managed_on_the_environment_that_owns_them(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    let devbox_id = EnvironmentId::new("devbox");
    page.click(cx, "scheduled-enabled-devbox-nightly");
    page.pick(cx, "scheduled-menu-devbox-nightly", "Run now");
    page.pick(cx, "scheduled-menu-devbox-nightly", "Delete");
    assert!(
        page.named(cx, "Delete Update packages on Devbox")
            && !page.named(cx, "Delete Tidy notes on Laptop"),
        "only the task asked about is being confirmed"
    );
    page.click(cx, "scheduled-confirm-devbox-nightly");
    let mut paused = nightly("Update packages", "p-api");
    paused.enabled = false;
    page.tasks(cx, "devbox", vec![paused]);
    page.click(cx, "scheduled-enabled-devbox-nightly");
    let id = || "nightly".to_owned();
    let toggle = |enabled| Command::SetScheduledTaskEnabled {
        environment_id: devbox_id.clone(),
        id: id(),
        enabled,
    };
    assert_eq!(
        page.sent(),
        vec![
            toggle(false),
            Command::RunScheduledTask {
                environment_id: devbox_id.clone(),
                id: id(),
            },
            Command::DeleteScheduledTask {
                environment_id: devbox_id.clone(),
                id: id(),
            },
            toggle(true),
        ]
    );
}

#[gpui_kit::test]
fn editing_shows_the_environment_but_does_not_change_it(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.pick(cx, "scheduled-menu-devbox-nightly", "Edit");
    assert!(page.named(cx, "Runs on Devbox"));
    page.click(cx, "task-environment");
    assert!(!page.named(cx, "Laptop"), "no menu opens");
    page.click(cx, "task-save");
    let (environment, input) = page.saved();
    assert_eq!(environment, "devbox");
    assert_eq!(input["id"], "nightly");
    assert_eq!(input["title"], "Update packages");
}

#[gpui_kit::test]
fn losing_the_connection_blocks_saving_and_keeps_what_was_typed(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start_task(cx);
    page.type_prompt(cx);
    page.pick(cx, "task-environment", "Devbox");
    page.push(
        cx,
        Update::EnvironmentUpserted(Environment {
            connection: ConnectionState::Disconnected,
            ..devbox()
        }),
    );
    assert!(page.says(cx, "Reconnect this environment before saving."));
    page.click(cx, "task-save");
    assert!(page.sent().is_empty());

    page.push(cx, Update::EnvironmentUpserted(devbox()));
    assert!(!page.says(cx, "Reconnect this environment before saving."));
    page.click(cx, "task-save");
    let (environment, input) = page.saved();
    assert_eq!(environment, "devbox");
    assert_eq!(input["title"], "Triage");
    assert_eq!(input["prompt"], "Sort the issues.");
}

#[gpui_kit::test]
fn without_the_operate_scope_tasks_are_read_only(cx: &mut TestAppContext) {
    const REASON: &str = "can't create or change scheduled tasks";
    let page = Page::open(cx);
    assert!(!page.says(cx, REASON), "not known to lack it");
    page.scopes(cx, "devbox", &["orchestration:read"]);
    assert!(page.says(cx, REASON));
    page.click(cx, "scheduled-enabled-devbox-nightly");
    page.click(cx, "scheduled-menu-devbox-nightly");
    assert!(!page.named(cx, "Run now"), "no menu opens");
    assert!(page.sent().is_empty());

    page.start_task(cx);
    page.pick(
        cx,
        "task-environment",
        "Devbox (no permission to schedule tasks)",
    );
    assert!(page.named(cx, "Runs on Laptop"), "it cannot be chosen");
}

#[gpui_kit::test]
fn a_new_task_starts_on_the_first_environment_that_allows_it(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.scopes(cx, "laptop", &["orchestration:read"]);
    page.scopes(cx, "devbox", &["orchestration:operate"]);
    page.click(cx, "scheduled-new");
    assert!(page.named(cx, "Runs on Devbox"));
}

#[gpui_kit::test]
fn an_older_server_is_not_offered_once_or_one_thread_tasks(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.push(
        cx,
        Update::EnvironmentUpserted(Environment {
            scheduled_tasks: TaskSupport::default(),
            ..devbox()
        }),
    );
    page.start_task(cx);
    page.type_prompt(cx);
    assert!(page.named(cx, "Once"));
    page.pick(cx, "task-environment", "Devbox");
    assert!(!page.named(cx, "Once"));
    page.step(cx, &|window, _| {
        assert!(window.try_find("task-destination").is_none())
    });
    page.click(cx, "task-save");
    let (_, input) = page.saved();
    assert!(input.get("threadMode").is_none(), "it would not know it");
}

#[gpui_kit::test]
fn a_one_time_schedule_survives_the_switch_but_an_older_server_cannot_save_it(
    cx: &mut TestAppContext,
) {
    let page = Page::open(cx);
    page.push(
        cx,
        Update::EnvironmentUpserted(Environment {
            scheduled_tasks: TaskSupport::default(),
            ..devbox()
        }),
    );
    page.start_task(cx);
    page.type_prompt(cx);
    page.click(cx, "task-kind-once");
    page.pick(cx, "task-environment", "Devbox");
    assert!(page.says(cx, "This environment runs an older server."));
    page.click(cx, "task-save");
    assert!(page.sent().is_empty());
    page.pick(cx, "task-environment", "Laptop");
    page.click(cx, "task-save");
    let (environment, input) = page.saved();
    assert_eq!(environment, "laptop");
    assert_eq!(input["schedule"]["type"], "once");
}

#[gpui_kit::test]
fn a_late_answer_does_not_close_the_form_opened_since(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.start_task(cx);
    page.type_prompt(cx);
    page.click(cx, "task-save");
    page.click(cx, "task-cancel");
    // Even with the page itself closed and opened again.
    page.click(cx, "scheduled-close");
    page.step(cx, &|window, cx| {
        page.workspace
            .update(cx, |ws, cx| ws.open_scheduled_tasks(window, cx));
    });
    page.start_task(cx);
    page.type_prompt(cx);
    page.pick(cx, "task-environment", "Devbox");
    page.click(cx, "task-save");
    page.push(
        cx,
        Update::ScheduledTaskActionDone {
            action: kiln_app::model::TaskAction::Save(1),
            result: Ok(()),
        },
    );
    assert!(page.named(cx, "Runs on Devbox"), "the second save is open");
    page.push(
        cx,
        Update::ScheduledTaskActionDone {
            action: kiln_app::model::TaskAction::Save(2),
            result: Ok(()),
        },
    );
    assert!(!page.named(cx, "Runs on Devbox"));
}

#[gpui_kit::test]
fn a_failed_scope_read_does_not_unlock_a_read_only_environment(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.scopes(cx, "devbox", &["orchestration:read"]);
    page.push(
        cx,
        Update::MachineAccess {
            environment_id: EnvironmentId::new("devbox"),
            access: EnvironmentAccess::default(),
        },
    );
    page.click(cx, "scheduled-enabled-devbox-nightly");
    assert!(page.sent().is_empty());
}

#[gpui_kit::test]
fn machines_of_the_same_name_are_told_apart(cx: &mut TestAppContext) {
    let page = Page::open(cx);
    page.push(
        cx,
        Update::EnvironmentUpserted(Environment {
            label: "Laptop".into(),
            ..devbox()
        }),
    );
    page.click(cx, "scheduled-new");
    page.pick(cx, "task-environment", "Laptop (devbox)");
    assert!(page.named(cx, "Runs on Laptop (devbox)"));
}

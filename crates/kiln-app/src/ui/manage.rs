//! Renaming, archiving and removing projects and threads from the sidebar: the context menus
//! (right-click, or the "…" button on a row), the rename prompt and the confirmation for
//! destructive actions. What each action means lives in [`crate::model::manage`].

use std::rc::Rc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::pull_request_panel::ThreadPullRequest;
use crate::model::{Confirmation, ProjectId, ThreadId, snooze};
use crate::theme::ActiveTokens as _;

pub(super) struct RenameDialog {
    project: ProjectId,
    input: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

/// A thread's title being edited in place in its sidebar row (T3's inline rename): Enter saves,
/// Escape cancels, and clicking away saves.
pub(super) struct InlineRename {
    pub(super) thread: ThreadId,
    pub(super) input: Entity<InputState>,
    _subscription: Subscription,
}

/// The *Snooze → Custom…* prompt: how long, or until when.
pub(super) struct CustomSnoozeDialog {
    thread: ThreadId,
    input: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

/// What a project's menu needs to know, copied out of the state so the menu can be rebuilt
/// whenever it opens.
#[derive(Clone)]
pub(super) struct ProjectMenu {
    pub id: ProjectId,
    pub name: String,
    pub path: String,
    pub archived: bool,
    pub pinned: bool,
    /// The folder is on this computer, so it can be shown in the file manager.
    pub local: bool,
}

#[derive(Clone)]
pub(super) struct ThreadMenu {
    pub id: ThreadId,
    pub archived: bool,
    /// A running thread cannot be archived (as in T3).
    pub running: bool,
    /// The thread is in the Settled section.
    pub settled: bool,
    pub pinned: bool,
    /// Hidden by a snooze right now.
    pub snoozed: bool,
    pub can_snooze: bool,
    pub can_mark_unread: bool,
    pub regenerating_title: bool,
    pub auto_settle_enabled: bool,
    pub branch: Option<String>,
    /// The thread's worktree, else its project's folder.
    pub path: Option<String>,
    /// The thread's project, for the project actions (the list layouts that do not group by
    /// project have no project header to put them on).
    pub project: Option<ProjectMenu>,
    pub show_project_actions: bool,
    /// The thread's linked pull requests, for the Pull requests submenu.
    pub pull_requests: Vec<PullRequestMenuItem>,
    /// Those the Pull request tab can show: the same, else the one the thread's branch has.
    pub shown_pull_requests: Vec<ThreadPullRequest>,
    /// The thread's linked issues, for the Issues submenu.
    pub issues: Vec<IssueMenuItem>,
}

/// One linked issue in a thread's menu.
#[derive(Clone)]
pub(super) struct IssueMenuItem {
    pub id: String,
    pub display_key: String,
    pub url: String,
}

/// One linked pull request in a thread's menu.
#[derive(Clone)]
pub(super) struct PullRequestMenuItem {
    pub number: u64,
    pub url: String,
    pub state: &'static str,
    /// `Some(true)`: offer Watch for changes; `Some(false)`: offer Stop watching.
    pub watch_action: Option<bool>,
}

type MenuBuilder = Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

fn file_manager_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Reveal in Finder"
    } else {
        "Show in file manager"
    }
}

fn project_item(
    workspace: &Entity<Workspace>,
    info: &ProjectMenu,
    label: &'static str,
    run: fn(&mut Workspace, &ProjectMenu, &mut Window, &mut Context<Workspace>),
) -> PopupMenuItem {
    let (workspace, info) = (workspace.clone(), info.clone());
    PopupMenuItem::new(label).on_click(move |_, window, cx| {
        let info = info.clone();
        workspace.update(cx, |this, cx| run(this, &info, window, cx));
    })
}

/// The entries about a project that change it (T3's project menu, and Rename / Archive /
/// Remove): pin, settings, rename, archive and removal.
fn project_edit_items(
    mut menu: PopupMenu,
    workspace: &Entity<Workspace>,
    info: &ProjectMenu,
) -> PopupMenu {
    let item = |label, run| project_item(workspace, info, label, run);
    menu = menu.item(if info.pinned {
        item("Unpin project", |this, info, _, cx| {
            this.set_project_pinned(&info.id, false, cx)
        })
    } else {
        item("Pin project", |this, info, _, cx| {
            this.set_project_pinned(&info.id, true, cx)
        })
    });
    menu = menu
        .item(item("Project settings", |this, info, window, cx| {
            this.open_project_settings(&info.id, window, cx)
        }))
        .item(item("Rename project…", |this, info, window, cx| {
            this.open_rename_project(&info.id, window, cx)
        }));
    menu = menu.item(if info.archived {
        item("Unarchive project", |this, info, window, cx| {
            this.set_project_archived(&info.id, false, window, cx)
        })
    } else {
        item("Archive project", |this, info, window, cx| {
            this.set_project_archived(&info.id, true, window, cx)
        })
    });
    menu.separator()
        .item(item("Remove project…", |this, info, _, cx| {
            this.ask_remove_project(&info.id, cx)
        }))
}

/// One project's entries of a menu: its path, folder, then what changes it.
fn project_items(
    mut menu: PopupMenu,
    workspace: &Entity<Workspace>,
    info: &ProjectMenu,
    new_thread: bool,
) -> PopupMenu {
    let item = |label, run| project_item(workspace, info, label, run);
    if new_thread {
        menu = menu.item(item("New thread", |this, info, window, cx| {
            this.new_thread_in(&info.id, window, cx)
        }));
    }
    menu = menu.item(item("Copy path", |this, info, _, cx| {
        this.copy_text(&info.path, "Path copied", cx)
    }));
    if info.local {
        menu = menu.item(item(file_manager_label(), |this, info, _, cx| {
            cx.reveal_path(std::path::Path::new(&info.path));
            this.info = None;
            cx.notify();
        }));
    }
    project_edit_items(menu.separator(), workspace, info)
}

/// The menu of a group of the by-project list. The group stands for the same repository on
/// several machines, so each machine's copy gets its own entries under the machine's name; the
/// first (this computer's) takes new threads.
pub(super) fn project_group_menu(
    workspace: Entity<Workspace>,
    members: Vec<(String, ProjectMenu)>,
) -> MenuBuilder {
    Box::new(move |mut menu, window, cx| {
        let several = members.len() > 1;
        for (ix, (machine, info)) in members.iter().enumerate() {
            if several {
                if ix > 0 {
                    menu = menu.separator();
                }
                menu = menu.item(PopupMenuItem::new(machine.clone()).disabled(true));
            }
            menu = project_items(menu, &workspace, info, ix == 0);
        }
        if let Some((_, project)) = members.first() {
            let entity = workspace.clone();
            let id = project.id.clone();
            menu = menu
                .separator()
                .submenu("Move to workspace", window, cx, move |menu, _, cx| {
                    super::workspaces::project_workspace_items(menu, &entity, &id, cx)
                });
        }
        menu
    })
}

/// The snooze presets for a thread, then *Custom…*: the thread menu's *Snooze* submenu and the
/// row's snooze button.
pub(super) fn snooze_menu(
    workspace: Entity<Workspace>,
    id: ThreadId,
    can_snooze: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |mut menu, _, _| {
        let presets = snooze::resolve_presets(&snooze::DEFAULT_PRESETS, &chrono::Local::now());
        for preset in &presets {
            let (workspace, id, until) = (workspace.clone(), id.clone(), preset.until);
            menu = menu.item(
                PopupMenuItem::new(if preset.when.is_empty() {
                    preset.label.clone()
                } else {
                    format!("{}  ·  {}", preset.label, preset.when)
                })
                .disabled(!can_snooze)
                .on_click(move |_, _, cx| {
                    workspace.update(cx, |this, cx| this.snooze_thread(&id, until, cx));
                }),
            );
        }
        let (workspace, id) = (workspace.clone(), id.clone());
        menu.separator().item(
            PopupMenuItem::new("Custom…")
                .disabled(!can_snooze)
                .on_click(move |_, window, cx| {
                    workspace.update(cx, |this, cx| this.open_custom_snooze(&id, window, cx));
                }),
        )
    }
}

/// Lets a screen reader press a button that opens a `dropdown_menu`. The menu opens on the
/// pointer's press and not on the button's click, so GPUI finds no click listener and offers no
/// accessible Click. With one, even an empty one, it does, and carries it out as a press and
/// release at the button's centre: the pointer's own way in.
pub(super) fn accessible_menu_button(button: Button) -> Button {
    button.on_click(|_, _, _| {})
}

/// The items of a thread's menu, after T3's `buildThreadActionMenuItems`.
pub(super) fn thread_menu(workspace: Entity<Workspace>, info: Rc<ThreadMenu>) -> MenuBuilder {
    Box::new(move |menu, window, cx| {
        let item = |label: &'static str,
                    run: fn(&mut Workspace, &ThreadMenu, &mut Window, &mut Context<Workspace>)| {
            let (workspace, info) = (workspace.clone(), info.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let info = info.clone();
                workspace.update(cx, |this, cx| run(this, &info, window, cx));
            })
        };
        let mut menu = menu;
        if info.archived {
            menu = menu.item(item("Unarchive thread", |this, info, window, cx| {
                this.unarchive_thread(&info.id, window, cx)
            }));
        } else {
            menu = menu.item(if info.pinned {
                item("Unpin thread", |this, info, window, cx| {
                    this.unpin_thread(&info.id, window, cx)
                })
            } else {
                item("Pin thread", |this, info, _, cx| {
                    this.pin_thread(&info.id, cx)
                })
            });
            menu = menu.item(if info.settled {
                item("Un-settle thread", |this, info, _, cx| {
                    this.set_thread_settled(&info.id, false, cx)
                })
            } else {
                item("Settle thread", |this, info, _, cx| {
                    this.set_thread_settled(&info.id, true, cx)
                })
                .disabled(info.running)
            });
            menu = if info.snoozed {
                menu.item(item("Wake thread", |this, info, _, cx| {
                    this.wake_thread(&info.id, cx)
                }))
            } else {
                menu.submenu(
                    "Snooze",
                    window,
                    cx,
                    snooze_menu(workspace.clone(), info.id.clone(), info.can_snooze),
                )
            };
            menu = menu
                .separator()
                .item(item("Rename thread", |this, info, window, cx| {
                    this.open_rename_thread(&info.id, window, cx)
                }))
                .item(
                    item(
                        if info.regenerating_title {
                            "Regenerating…"
                        } else {
                            "Regenerate title"
                        },
                        |this, info, _, cx| this.regenerate_thread_title(&info.id, cx),
                    )
                    .disabled(info.regenerating_title),
                );
            if info.can_mark_unread {
                menu = menu.item(item("Mark unread", |this, info, _, cx| {
                    this.mark_thread_unread(&info.id, cx)
                }));
            }
            let (workspace_for_auto, auto_info) = (workspace.clone(), info.clone());
            menu = menu.submenu("Auto-settle behavior", window, cx, move |menu, _, _| {
                let choice = |label: &'static str, enabled: bool| {
                    let (workspace, id) = (workspace_for_auto.clone(), auto_info.id.clone());
                    PopupMenuItem::new(label)
                        .checked(auto_info.auto_settle_enabled == enabled)
                        .on_click(move |_, _, cx| {
                            workspace.update(cx, |this, cx| {
                                this.set_thread_auto_settle(&id, enabled, cx)
                            });
                        })
                };
                menu.item(choice("Follow settings", true))
                    .item(choice("Never", false))
            });
        }
        // Pull requests ▸ Open #7, Show checks and comments for #7, Unlink #7: what the sidebar
        // badge and header chip name.
        if !info.pull_requests.is_empty() || !info.shown_pull_requests.is_empty() {
            let (workspace_for_prs, prs_info) = (workspace.clone(), info.clone());
            menu = menu
                .separator()
                .submenu("Pull requests", window, cx, move |menu, _, _| {
                    let mut menu = menu.scrollable(true);
                    for pr in prs_info.pull_requests.iter().take(8) {
                        let url = pr.url.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!("Open #{} · {}", pr.number, pr.state))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        );
                    }
                    if !prs_info.pull_requests.is_empty() {
                        menu = menu.separator();
                    }
                    for pr in &prs_info.shown_pull_requests {
                        let (workspace, id, key) = (
                            workspace_for_prs.clone(),
                            prs_info.id.clone(),
                            pr.key.clone(),
                        );
                        let label = format!("Show checks and comments for {}", pr.name);
                        menu =
                            menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                workspace.update(cx, |this, cx| {
                                    this.show_pull_request(&id, &key, window, cx)
                                });
                            }));
                    }
                    // Watch for changes #7 / Stop watching #7 (T3's pull request panel): the
                    // agent wakes when checks finish, someone comments, or the branch conflicts.
                    let watchable: Vec<_> = prs_info
                        .pull_requests
                        .iter()
                        .take(8)
                        .filter_map(|pr| Some((pr, pr.watch_action?)))
                        .collect();
                    if !watchable.is_empty() {
                        menu = menu.separator();
                    }
                    for (pr, watching) in watchable {
                        let (workspace, id, url) = (
                            workspace_for_prs.clone(),
                            prs_info.id.clone(),
                            pr.url.clone(),
                        );
                        let label = if watching {
                            format!("Watch #{} for changes", pr.number)
                        } else {
                            format!("Stop watching #{}", pr.number)
                        };
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            workspace.update(cx, |this, cx| {
                                this.set_pull_request_watching(&id, &url, watching, cx)
                            });
                        }));
                    }
                    menu = menu.separator();
                    for pr in prs_info.pull_requests.iter().take(8) {
                        let (workspace, id, url) = (
                            workspace_for_prs.clone(),
                            prs_info.id.clone(),
                            pr.url.clone(),
                        );
                        menu = menu.item(
                            PopupMenuItem::new(format!("Unlink #{}", pr.number)).on_click(
                                move |_, _, cx| {
                                    workspace.update(cx, |this, cx| {
                                        this.unlink_pull_request(&id, &url, cx)
                                    });
                                },
                            ),
                        );
                    }
                    menu
                });
        }
        // Issues ▸ Open #12, Unlink #12: what the sidebar badge and header chip name.
        if !info.issues.is_empty() {
            let (workspace_for_issues, issues_info) = (workspace.clone(), info.clone());
            menu =
                menu.separator()
                    .submenu("Issues", window, cx, move |mut menu, _, _| {
                        for issue in issues_info.issues.iter().take(8) {
                            let url = issue.url.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("Open {}", issue.display_key))
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            );
                        }
                        menu = menu.separator();
                        for issue in issues_info.issues.iter().take(8) {
                            let (workspace, id, issue_id) = (
                                workspace_for_issues.clone(),
                                issues_info.id.clone(),
                                issue.id.clone(),
                            );
                            menu = menu.item(
                                PopupMenuItem::new(format!("Unlink {}", issue.display_key))
                                    .on_click(move |_, _, cx| {
                                        workspace.update(cx, |this, cx| {
                                            this.unlink_issue(&id, &issue_id, cx)
                                        });
                                    }),
                            );
                        }
                        menu
                    });
        }
        // Copy ▸ Path, Branch, Thread ID.
        let (workspace_for_copy, copy_info) = (workspace.clone(), info.clone());
        menu = menu
            .separator()
            .submenu("Copy", window, cx, move |mut menu, _, _| {
                let copy = |label: &'static str, text: String, what: &'static str| {
                    let workspace = workspace_for_copy.clone();
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let text = text.clone();
                        workspace.update(cx, |this, cx| this.copy_text(&text, what, cx));
                    })
                };
                if let Some(path) = &copy_info.path {
                    menu = menu.item(copy("Path", path.clone(), "Path copied"));
                }
                if let Some(branch) = &copy_info.branch {
                    menu = menu.item(copy("Branch", branch.clone(), "Branch copied"));
                }
                menu.item(copy(
                    "Thread ID",
                    copy_info.id.as_str().to_owned(),
                    "Thread ID copied",
                ))
            });
        if let Some(project) = &info.project {
            let project_settings = project_item(
                &workspace,
                project,
                "Project settings",
                |this, info, window, cx| this.open_project_settings(&info.id, window, cx),
            );
            menu = menu.item(project_settings);
            if info.show_project_actions {
                let (workspace, project) = (workspace.clone(), project.clone());
                menu = menu.submenu(
                    format!("Project: {}", project.name),
                    window,
                    cx,
                    move |menu, _, _| project_edit_items(menu, &workspace, &project),
                );
            }
        }
        if !info.archived {
            menu = menu.separator().item(
                item("Archive thread", |this, info, window, cx| {
                    this.request_archive_thread(&info.id, window, cx)
                })
                .disabled(info.running),
            );
        } else {
            menu = menu.separator();
        }
        menu.item(item("Delete", |this, info, window, cx| {
            this.ask_delete_thread(&info.id, window, cx)
        }))
    })
}

impl Workspace {
    pub(super) fn project_menu_info(&self, id: &ProjectId) -> Option<ProjectMenu> {
        let project = self.state.project(id)?;
        let local = self.state.environments().iter().any(|e| {
            e.id == project.environment_id && e.kind == crate::model::EnvironmentKind::Local
        });
        Some(ProjectMenu {
            id: id.clone(),
            name: project.name.clone(),
            path: project.workspace_root.clone(),
            archived: project.archived,
            pinned: project.pinned,
            local,
        })
    }

    pub(super) fn thread_menu_info(&self, id: &ThreadId) -> Option<ThreadMenu> {
        let thread = self.state.thread(id)?;
        let now = chrono::Utc::now();
        let running = matches!(
            self.state.thread_status(id),
            Some(crate::model::ThreadStatus::Running | crate::model::ThreadStatus::Waiting)
        );
        let path = thread.worktree_path.clone().or_else(|| {
            self.state
                .project(&thread.project_id)
                .map(|p| p.workspace_root.clone())
        });
        Some(ThreadMenu {
            id: id.clone(),
            archived: thread.archived,
            running,
            settled: thread.activity.settled,
            pinned: thread.activity.pinned_at.is_some(),
            snoozed: thread
                .activity
                .snoozed_until
                .is_some_and(|until| until > now),
            can_snooze: thread.can_snooze(now),
            can_mark_unread: self.state.can_mark_unread(id),
            regenerating_title: thread.activity.regenerating_title,
            auto_settle_enabled: !thread.activity.auto_settle_disabled,
            branch: thread.branch.clone(),
            path,
            project: self.project_menu_info(&thread.project_id),
            // By-project mode has the project's own header menu.
            show_project_actions: self.state.list_mode()
                != crate::model::SidebarListMode::ByProject,
            shown_pull_requests: self.state.thread_pull_requests(thread),
            pull_requests: thread
                .pull_requests
                .links
                .iter()
                .map(|link| PullRequestMenuItem {
                    number: link.number,
                    url: link.url.clone(),
                    state: link.display_state().label(),
                    watch_action: self.state.pull_request_watch_action(id, &link.url),
                })
                .collect(),
            issues: thread
                .issues
                .links
                .iter()
                .map(|link| IssueMenuItem {
                    id: link.id.clone(),
                    display_key: link.display_key.clone(),
                    url: link.url.clone(),
                })
                .collect(),
        })
    }

    // ---- simple actions ------------------------------------------------------------

    pub(super) fn copy_text(&mut self, text: &str, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.info = Some(what.to_owned());
        cx.notify();
    }

    /// Archives a thread, asking first when the settings say to.
    pub fn request_archive_thread(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = self.state.thread_archive_prompt(id);
        self.ask(prompt, window, cx);
    }

    pub fn archive_thread(&mut self, id: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let outcome = self.state.archive_thread(id, chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
    }

    /// Moves a thread to Settled, or back. It moves when the server says so (it refuses a
    /// running thread, or one waiting on the user).
    pub fn set_thread_settled(&mut self, id: &ThreadId, settled: bool, cx: &mut Context<Self>) {
        let command = self.state.set_thread_settled(id, settled);
        self.execute(command);
        cx.notify();
    }

    pub fn pin_thread(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        let command = self.state.set_thread_pinned(id, true);
        self.execute(command);
        cx.notify();
    }

    /// Unpins a thread, asking first when the settings say to.
    pub fn unpin_thread(&mut self, id: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.state.thread_unpin_prompt(id);
        self.ask(prompt, window, cx);
    }

    pub fn snooze_thread(
        &mut self,
        id: &ThreadId,
        until: chrono::DateTime<chrono::Utc>,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.snooze_thread(id, until, chrono::Utc::now());
        self.execute(command);
        cx.notify();
    }

    pub fn wake_thread(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        let command = self.state.wake_thread(id, chrono::Utc::now());
        self.execute(command);
        cx.notify();
    }

    pub fn mark_thread_unread(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        let command = self.state.mark_thread_unread(id);
        self.execute(command);
        cx.notify();
    }

    pub fn regenerate_thread_title(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        let command = self.state.regenerate_thread_title(id);
        self.execute(command);
        cx.notify();
    }

    pub fn set_thread_auto_settle(&mut self, id: &ThreadId, enabled: bool, cx: &mut Context<Self>) {
        let command = self.state.set_thread_auto_settle(id, enabled);
        self.execute(command);
        cx.notify();
    }

    pub fn unlink_pull_request(&mut self, id: &ThreadId, url: &str, cx: &mut Context<Self>) {
        let command = self.state.unlink_pull_request(id, url);
        self.execute(command);
        cx.notify();
    }

    pub fn set_pull_request_watching(
        &mut self,
        id: &ThreadId,
        url: &str,
        watching: bool,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.set_pull_request_watching(id, url, watching);
        self.execute(command);
        cx.notify();
    }

    pub fn unlink_issue(&mut self, id: &ThreadId, issue_id: &str, cx: &mut Context<Self>) {
        let command = self.state.unlink_issue(id, issue_id);
        self.execute(command);
        cx.notify();
    }

    pub fn set_project_pinned(&mut self, id: &ProjectId, pinned: bool, cx: &mut Context<Self>) {
        let command = self.state.set_project_pinned(id, pinned);
        self.execute(command);
        cx.notify();
    }

    pub fn unarchive_thread(&mut self, id: &ThreadId, _: &mut Window, cx: &mut Context<Self>) {
        let command = self.state.unarchive_thread(id);
        self.execute(command);
        cx.notify();
    }

    pub fn set_project_archived(
        &mut self,
        id: &ProjectId,
        archived: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = self
            .state
            .set_project_archived(id, archived, chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
    }

    // ---- rename ----------------------------------------------------------------------

    pub fn open_rename_project(
        &mut self,
        id: &ProjectId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self.state.project(id).map(|p| p.name.clone()) else {
            return;
        };
        self.palette = None;
        self.confirm = None;
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
        });
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_rename(window, cx);
                }
            });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.rename = Some(RenameDialog {
            project: id.clone(),
            input,
            error: None,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Edits a thread's title in its sidebar row.
    pub fn open_rename_thread(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.state.thread(id).map(|t| t.title.clone()) else {
            return;
        };
        self.palette = None;
        self.confirm = None;
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| {
            input.set_value(title, window, cx);
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    this.commit_inline_rename(window, cx)
                }
                _ => {}
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.inline_rename = Some(InlineRename {
            thread: id.clone(),
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Saves the title being edited in place. An empty title is refused (the old one stays).
    pub(super) fn commit_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.inline_rename.take() else {
            return;
        };
        let text = edit.input.read(cx).value().to_string();
        match self.state.rename_thread(&edit.thread, &text) {
            Ok(command) => self.execute(command),
            Err(message) => self.notice = Some(message),
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn cancel_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inline_rename.take().is_some() {
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn close_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn submit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.rename else {
            return;
        };
        let text = dialog.input.read(cx).value().to_string();
        match self.state.rename_project(&dialog.project, &text) {
            Ok(command) => {
                self.execute(command);
                self.close_rename(window, cx);
            }
            Err(message) => {
                if let Some(dialog) = &mut self.rename {
                    dialog.error = Some(message);
                }
                cx.notify();
            }
        }
    }

    pub(super) fn render_rename(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dialog = self.rename.as_ref().expect("dialog is open");
        let card = div()
            .id("rename-dialog")
            .test_support()
            .key_context("RenameDialog")
            .flex()
            .flex_col()
            .gap_2()
            .w(px(420.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Rename project"),
            )
            .child(Input::new(&dialog.input))
            .when_some(dialog.error.clone(), |d, error| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .child(error),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("rename-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_rename(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("rename-submit")
                            .primary()
                            .small()
                            .label("Save")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit_rename(window, cx)),
                            ),
                    ),
            );
        backdrop(
            "rename-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, window, cx| this.close_rename(window, cx)),
        )
    }

    // ---- custom snooze -----------------------------------------------------------------

    /// *Snooze → Custom…*: asks how long (`90m`, `3h`, `2d`) or until when (`2026-12-25 09:00`).
    pub fn open_custom_snooze(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        self.confirm = None;
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("3h, 90m, 2d, 18:30 or 2026-12-25 09:00")
        });
        let subscription = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_custom_snooze(cx);
            }
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.custom_snooze = Some(CustomSnoozeDialog {
            thread: id.clone(),
            input,
            error: None,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn close_custom_snooze(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.custom_snooze = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn submit_custom_snooze(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &self.custom_snooze else {
            return;
        };
        let text = dialog.input.read(cx).value().to_string();
        let thread = dialog.thread.clone();
        match snooze::parse_custom(&text, &chrono::Local::now()) {
            Some(until) => {
                self.custom_snooze = None;
                self.snooze_thread(&thread, until, cx);
            }
            None => {
                if let Some(dialog) = &mut self.custom_snooze {
                    dialog.error = Some(
                        "Use a length of time (3h, 90m, 2d) or a time in the future (18:30, 2026-12-25 09:00)."
                            .into(),
                    );
                }
                cx.notify();
            }
        }
    }

    pub(super) fn render_custom_snooze(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dialog = self.custom_snooze.as_ref().expect("dialog is open");
        let card = div()
            .id("custom-snooze-dialog")
            .test_support()
            .key_context("CustomSnooze")
            .flex()
            .flex_col()
            .gap_2()
            .w(px(420.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Snooze thread"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("It comes back at that time, or sooner if it needs you."),
            )
            .child(Input::new(&dialog.input))
            .when_some(dialog.error.clone(), |d, error| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .child(error),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("custom-snooze-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_custom_snooze(window, cx)
                            })),
                    )
                    .child(
                        Button::new("custom-snooze-submit")
                            .primary()
                            .small()
                            .label("Snooze")
                            .on_click(cx.listener(|this, _, _, cx| this.submit_custom_snooze(cx))),
                    ),
            );
        backdrop(
            "custom-snooze-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, window, cx| this.close_custom_snooze(window, cx)),
        )
    }

    // ---- confirmation -----------------------------------------------------------------

    /// Removing a project always asks.
    pub fn ask_remove_project(&mut self, id: &ProjectId, cx: &mut Context<Self>) {
        self.show_confirm(self.state.project_removal_prompt(id), cx);
    }

    pub(super) fn ask_remove_environment(
        &mut self,
        id: &crate::model::EnvironmentId,
        cx: &mut Context<Self>,
    ) {
        self.show_confirm(self.state.environment_removal_prompt(id), cx);
    }

    /// Deleting a thread asks first unless the device's settings say otherwise.
    pub fn ask_delete_thread(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = self.state.thread_deletion_prompt(id);
        self.ask(prompt, window, cx);
    }

    /// Deleting a thread of the archived browser.
    pub fn ask_delete_archived_thread(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = self.state.archived_deletion_prompt(id);
        self.ask(prompt, window, cx);
    }

    pub(super) fn show_confirm(&mut self, prompt: Option<Confirmation>, cx: &mut Context<Self>) {
        if prompt.is_some() {
            self.rename = None;
            self.inline_rename = None;
            self.palette = None;
            self.confirm = prompt;
            cx.notify();
        }
    }

    /// Asks the user, unless the device's confirmation settings say this goes ahead without.
    fn ask(&mut self, prompt: Option<Confirmation>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = prompt else {
            return;
        };
        if self.state.requires_confirmation(&prompt.action) {
            self.show_confirm(Some(prompt), cx);
        } else {
            let outcome = self.state.confirmed(&prompt.action, chrono::Utc::now());
            self.follow_selection(outcome, window, cx);
        }
    }

    pub(super) fn close_confirm(&mut self, cx: &mut Context<Self>) {
        self.confirm = None;
        cx.notify();
    }

    pub(super) fn accept_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.confirm.take() else {
            return;
        };
        if matches!(
            prompt.action,
            crate::model::ConfirmedAction::DeleteWorkspace(_)
        ) {
            let outcome = self.edit_workspaces(
                |state| state.confirmed(&prompt.action, chrono::Utc::now()),
                cx,
            );
            self.follow_selection(outcome, window, cx);
            return;
        }
        let outcome = self.state.confirmed(&prompt.action, chrono::Utc::now());
        self.follow_selection(outcome, window, cx);
    }

    pub(super) fn render_confirm(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let prompt = self.confirm.as_ref().expect("dialog is open");
        let card = div()
            .id("confirm-dialog")
            .test_support()
            .role(Role::AlertDialog)
            .aria_label(format!("{} {}", prompt.title, prompt.detail.join(" ")))
            .flex()
            .flex_col()
            .gap_2()
            .w(px(460.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(prompt.title.clone()),
            )
            .children(prompt.detail.iter().map(|line| {
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(line.clone())
            }))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("confirm-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_confirm(cx))),
                    )
                    .child({
                        let accept = Button::new("confirm-accept")
                            .small()
                            .label(prompt.confirm_label.clone())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.accept_confirm(window, cx)),
                            );
                        if prompt.destructive {
                            accept.danger()
                        } else {
                            accept.primary()
                        }
                    }),
            );
        backdrop(
            "confirm-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, _, cx| this.close_confirm(cx)),
        )
    }

    /// Renames the selected thread in its sidebar row (command palette).
    pub(super) fn rename_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.state.selected().cloned() {
            self.open_rename_thread(&id, window, cx);
        }
    }
}

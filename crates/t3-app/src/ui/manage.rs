//! Renaming, archiving and removing projects and threads from the sidebar: the context menus
//! (right-click, or the "…" button on a row), the rename prompt and the confirmation for
//! destructive actions. What each action means lives in [`crate::model::manage`].

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{Confirmation, ProjectId, ThreadId};
use crate::theme::ActiveTokens as _;

enum RenameTarget {
    Project(ProjectId),
    Thread(ThreadId),
}

pub(super) struct RenameDialog {
    target: RenameTarget,
    heading: &'static str,
    input: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

/// What a project's menu needs to know, copied out of the state so the menu can be rebuilt
/// whenever it opens.
#[derive(Clone)]
pub(super) struct ProjectMenu {
    pub id: ProjectId,
    pub path: String,
    pub archived: bool,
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
    /// The thread's worktree, else its project's folder.
    pub path: Option<String>,
}

type MenuBuilder = Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

fn file_manager_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Reveal in Finder"
    } else {
        "Show in file manager"
    }
}

/// One project's entries of a menu: its path, folder, rename, archive and removal.
fn project_items(
    mut menu: PopupMenu,
    workspace: &Entity<Workspace>,
    info: &ProjectMenu,
    new_thread: bool,
) -> PopupMenu {
    let item =
        |label: &'static str,
         run: fn(&mut Workspace, &ProjectMenu, &mut Window, &mut Context<Workspace>)| {
            let (workspace, info) = (workspace.clone(), info.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let info = info.clone();
                workspace.update(cx, |this, cx| run(this, &info, window, cx));
            })
        };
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
    menu.separator()
        .item(item("Rename project…", |this, info, window, cx| {
            this.open_rename_project(&info.id, window, cx)
        }))
        .item(if info.archived {
            item("Unarchive project", |this, info, window, cx| {
                this.set_project_archived(&info.id, false, window, cx)
            })
        } else {
            item("Archive project", |this, info, window, cx| {
                this.set_project_archived(&info.id, true, window, cx)
            })
        })
        .separator()
        .item(item("Remove project…", |this, info, _, cx| {
            this.ask_remove_project(&info.id, cx)
        }))
}

/// The menu of a group of the by-project list. The group stands for the same repository on
/// several machines, so each machine's copy gets its own entries under the machine's name; the
/// first (this computer's) takes new threads.
pub(super) fn project_group_menu(
    workspace: Entity<Workspace>,
    members: Vec<(String, ProjectMenu)>,
) -> MenuBuilder {
    Box::new(move |mut menu, _, _| {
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
        menu
    })
}

/// The items of a thread's menu.
pub(super) fn thread_menu(workspace: Entity<Workspace>, info: ThreadMenu) -> MenuBuilder {
    Box::new(move |menu, _, _| {
        let item = |label: &'static str, run: fn(&mut Workspace, &ThreadMenu, &mut Window, &mut Context<Workspace>)| {
            let (workspace, info) = (workspace.clone(), info.clone());
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let info = info.clone();
                workspace.update(cx, |this, cx| run(this, &info, window, cx));
            })
        };
        let mut menu = menu.item(item("Rename thread…", |this, info, window, cx| {
            this.open_rename_thread(&info.id, window, cx)
        }));
        menu = menu.item(if info.archived {
            item("Unarchive thread", |this, info, window, cx| {
                this.unarchive_thread(&info.id, window, cx)
            })
        } else {
            item("Archive thread", |this, info, window, cx| {
                this.archive_thread(&info.id, window, cx)
            })
            .disabled(info.running)
        });
        if !info.archived {
            menu = menu.item(if info.settled {
                item("Unsettle", |this, info, _, cx| {
                    this.set_thread_settled(&info.id, false, cx)
                })
            } else {
                item("Settle", |this, info, _, cx| {
                    this.set_thread_settled(&info.id, true, cx)
                })
                .disabled(info.running)
            });
        }
        menu = menu.separator();
        if info.path.is_some() {
            menu = menu.item(item("Copy path", |this, info, _, cx| {
                if let Some(path) = &info.path {
                    this.copy_text(path, "Path copied", cx)
                }
            }));
        }
        menu.item(item("Copy thread ID", |this, info, _, cx| {
            this.copy_text(info.id.as_str(), "Thread ID copied", cx)
        }))
        .separator()
        .item(item("Delete thread…", |this, info, _, cx| {
            this.ask_delete_thread(&info.id, cx)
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
            path: project.workspace_root.clone(),
            archived: project.archived,
            local,
        })
    }

    pub(super) fn thread_menu_info(&self, id: &ThreadId) -> Option<ThreadMenu> {
        let thread = self.state.thread(id)?;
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
            path,
        })
    }

    // ---- simple actions ------------------------------------------------------------

    pub(super) fn copy_text(&mut self, text: &str, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
        self.info = Some(what.to_owned());
        cx.notify();
    }

    pub fn archive_thread(&mut self, id: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        let command = self.state.archive_thread(id);
        self.execute(command);
        self.selection_changed(window, cx);
    }

    /// Moves a thread to Settled, or back. It moves when the server says so (it refuses a
    /// running thread, or one waiting on the user).
    pub fn set_thread_settled(&mut self, id: &ThreadId, settled: bool, cx: &mut Context<Self>) {
        let command = self.state.set_thread_settled(id, settled);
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
        let command = self.state.set_project_archived(id, archived);
        self.execute(command);
        self.selection_changed(window, cx);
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
        self.open_rename(
            RenameTarget::Project(id.clone()),
            "Rename project",
            &name,
            window,
            cx,
        );
    }

    pub fn open_rename_thread(
        &mut self,
        id: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.state.thread(id).map(|t| t.title.clone()) else {
            return;
        };
        self.open_rename(
            RenameTarget::Thread(id.clone()),
            "Rename thread",
            &title,
            window,
            cx,
        );
    }

    fn open_rename(
        &mut self,
        target: RenameTarget,
        heading: &'static str,
        current: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        self.confirm = None;
        let input = cx.new(|cx| InputState::new(window, cx));
        input.update(cx, |input, cx| {
            input.set_value(current.to_owned(), window, cx);
        });
        let subscription =
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_rename(window, cx);
                }
            });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.rename = Some(RenameDialog {
            target,
            heading,
            input,
            error: None,
            _subscription: subscription,
        });
        cx.notify();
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
        let result = match &dialog.target {
            RenameTarget::Project(id) => self.state.rename_project(id, &text),
            RenameTarget::Thread(id) => self.state.rename_thread(id, &text),
        };
        match result {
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
                    .child(dialog.heading),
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
            card,
            cx.listener(|this, _, window, cx| this.close_rename(window, cx)),
        )
    }

    // ---- confirmation -----------------------------------------------------------------

    pub fn ask_remove_project(&mut self, id: &ProjectId, cx: &mut Context<Self>) {
        self.ask(self.state.project_removal_prompt(id), cx);
    }

    pub(super) fn ask_remove_environment(
        &mut self,
        id: &crate::model::EnvironmentId,
        cx: &mut Context<Self>,
    ) {
        self.ask(self.state.environment_removal_prompt(id), cx);
    }

    pub fn ask_delete_thread(&mut self, id: &ThreadId, cx: &mut Context<Self>) {
        self.ask(self.state.thread_deletion_prompt(id), cx);
    }

    fn ask(&mut self, prompt: Option<Confirmation>, cx: &mut Context<Self>) {
        if prompt.is_some() {
            self.rename = None;
            self.palette = None;
            self.confirm = prompt;
            cx.notify();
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
        let command = self.state.confirmed(&prompt.action);
        self.execute(command);
        self.selection_changed(window, cx);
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
                    .child(
                        Button::new("confirm-accept")
                            .danger()
                            .small()
                            .label(prompt.confirm_label.clone())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.accept_confirm(window, cx)),
                            ),
                    ),
            );
        backdrop(
            "confirm-backdrop",
            card,
            cx.listener(|this, _, _, cx| this.close_confirm(cx)),
        )
    }

    /// Renames the selected thread (command palette).
    pub(super) fn rename_selected_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.state.selected().cloned() {
            self.open_rename_thread(&id, window, cx);
        }
    }
}

/// A dimmed full-window backdrop with `card` near the top; clicking the backdrop closes it.
fn backdrop(
    id: &'static str,
    card: impl IntoElement,
    close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_start()
        .justify_center()
        .pt(px(120.))
        .bg(black().opacity(0.25))
        .on_mouse_down(MouseButton::Left, close)
        .child(card)
}

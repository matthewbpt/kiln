//! Workspace controls shared by the sidebar, project menus, Settings and the palette.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::settings_nav::SettingsSection;
use crate::model::{Confirmation, ConfirmedAction, ProjectId, sidebar::project_group_key};
use crate::theme::ActiveTokens as _;

const ALL_PROJECTS: &str = "All projects";
const NEW_WORKSPACE: &str = "New workspace…";

#[derive(Clone)]
enum WorkspaceNameEdit {
    Create,
    CreateAndMove(ProjectId),
    Rename(String),
}

pub(super) struct WorkspaceNameDialog {
    edit: WorkspaceNameEdit,
    input: Entity<InputState>,
    error: Option<String>,
    _subscription: Subscription,
}

#[derive(Action, Clone, Debug, PartialEq)]
#[action(namespace = kiln, no_json)]
pub(super) struct SwitchWorkspace(pub(super) usize);

impl Workspace {
    pub(super) fn switch_workspace_shortcut(
        &mut self,
        action: &SwitchWorkspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action.0 == 0 {
            self.switch_workspace(None, cx);
        } else if let Some(workspace) = self.state.workspaces().get(action.0 - 1) {
            let id = workspace.id.clone();
            self.switch_workspace(Some(&id), cx);
        }
    }

    pub(super) fn switch_workspace(&mut self, id: Option<&str>, cx: &mut Context<Self>) {
        self.edit_workspaces(|state| state.set_active_workspace(id), cx);
    }

    pub(super) fn render_workspace_switcher(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.state.active_workspace();
        let name = self
            .state
            .workspaces()
            .iter()
            .find(|workspace| Some(workspace.id.as_str()) == active)
            .map_or(ALL_PROJECTS, |workspace| workspace.name.as_str());
        let entity = cx.entity();
        div().flex().flex_none().px_2().pb_1().child(
            Button::new("workspace-switcher")
                .ghost()
                .small()
                .w_full()
                .accessibility_label(format!("Workspace, {name}"))
                .tooltip(name.to_owned())
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::Folder).xsmall())
                        .child(div().flex_1().truncate().child(name.to_owned()))
                        .child(Icon::new(IconName::ChevronDown).xsmall()),
                )
                .dropdown_menu(move |mut menu, _, cx| {
                    let state = &entity.read(cx).state;
                    let active = state.active_workspace();
                    let all = entity.clone();
                    menu = menu.scrollable(true).item(
                        PopupMenuItem::new(ALL_PROJECTS)
                            .checked(active.is_none())
                            .on_click(move |_, _, cx| {
                                all.update(cx, |this, cx| this.switch_workspace(None, cx));
                            }),
                    );
                    for workspace in state.workspaces() {
                        let entity = entity.clone();
                        let id = workspace.id.clone();
                        menu = menu.item(
                            PopupMenuItem::new(workspace.name.clone())
                                .checked(active == Some(id.as_str()))
                                .on_click(move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.switch_workspace(Some(&id), cx)
                                    });
                                }),
                        );
                    }
                    let create = entity.clone();
                    let manage = entity.clone();
                    menu.separator()
                        .item(
                            PopupMenuItem::new(NEW_WORKSPACE).on_click(move |_, window, cx| {
                                create.update(cx, |this, cx| {
                                    this.open_workspace_name(
                                        WorkspaceNameEdit::Create,
                                        "",
                                        window,
                                        cx,
                                    );
                                });
                            }),
                        )
                        .item(PopupMenuItem::new("Manage workspaces…").on_click(
                            move |_, window, cx| {
                                manage.update(cx, |this, cx| {
                                    this.open_settings_at(SettingsSection::Workspaces, window, cx);
                                });
                            },
                        ))
                }),
        )
    }
}

pub(super) fn project_workspace_items(
    mut menu: PopupMenu,
    entity: &Entity<Workspace>,
    project: &ProjectId,
    cx: &App,
) -> PopupMenu {
    let state = &entity.read(cx).state;
    let Some(key) = state.project(project).map(project_group_key) else {
        return menu;
    };
    let current = state.project_workspace(&key);
    let choice = |name: String, id: Option<String>| {
        let entity = entity.clone();
        let project = project.clone();
        PopupMenuItem::new(name)
            .checked(current == id.as_deref())
            .on_click(move |_, _, cx| {
                entity.update(cx, |this, cx| {
                    if let Some(key) = this.state.project(&project).map(project_group_key) {
                        this.edit_workspaces(
                            |state| state.assign_project_workspace(&key, id.as_deref()),
                            cx,
                        );
                    }
                });
            })
    };
    menu = menu.scrollable(true);
    for workspace in state.workspaces() {
        menu = menu.item(choice(workspace.name.clone(), Some(workspace.id.clone())));
    }
    let entity = entity.clone();
    let project = project.clone();
    menu.item(choice("No workspace".into(), None))
        .separator()
        .item(
            PopupMenuItem::new(NEW_WORKSPACE).on_click(move |_, window, cx| {
                entity.update(cx, |this, cx| {
                    this.open_workspace_name(
                        WorkspaceNameEdit::CreateAndMove(project.clone()),
                        "",
                        window,
                        cx,
                    );
                });
            }),
        )
}

impl Workspace {
    fn open_workspace_name(
        &mut self,
        edit: WorkspaceNameEdit,
        initial: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Workspace name"));
        if !initial.is_empty() {
            input.update(cx, |input, cx| input.set_value(initial, window, cx));
        }
        let subscription = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_workspace_name(window, cx);
            }
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.workspace_name = Some(WorkspaceNameDialog {
            edit,
            input,
            error: None,
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn close_workspace_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace_name = None;
        let focus = if self.settings_open {
            &self.settings_focus
        } else {
            &self.focus
        };
        focus.focus(window, cx);
        cx.notify();
    }

    fn submit_workspace_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.workspace_name else {
            return;
        };
        let name = dialog.input.read(cx).value().to_string();
        let edit = dialog.edit.clone();
        let result = self.edit_workspaces(
            |state| match edit {
                WorkspaceNameEdit::Create => {
                    let id = state.create_workspace(&name)?;
                    state.set_active_workspace(Some(&id));
                    Ok(())
                }
                WorkspaceNameEdit::CreateAndMove(project) => {
                    let key = state
                        .project(&project)
                        .map(project_group_key)
                        .ok_or_else(|| "The project is no longer available.".to_owned())?;
                    let id = state.create_workspace(&name)?;
                    state.assign_project_workspace(&key, Some(&id));
                    Ok(())
                }
                WorkspaceNameEdit::Rename(id) => state.rename_workspace(&id, &name).map(|_| ()),
            },
            cx,
        );
        match result {
            Ok(()) => self.close_workspace_name(window, cx),
            Err(error) => {
                if let Some(dialog) = &mut self.workspace_name {
                    dialog.error = Some(error);
                }
                cx.notify();
            }
        }
    }

    pub(super) fn render_workspace_name(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dialog = self
            .workspace_name
            .as_ref()
            .expect("workspace name dialog is open");
        let tokens = *cx.tokens();
        let rename = matches!(dialog.edit, WorkspaceNameEdit::Rename(_));
        let card = div()
            .id("workspace-name-dialog")
            .key_context("WorkspaceNameDialog")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(380.))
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
                    .child(if rename {
                        "Rename workspace"
                    } else {
                        "New workspace"
                    }),
            )
            .child(Input::new(&dialog.input))
            .when_some(dialog.error.clone(), |d, error| {
                d.child(
                    div()
                        .id("workspace-name-error")
                        .test_support()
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
                        Button::new("workspace-name-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_workspace_name(window, cx)
                            })),
                    )
                    .child(
                        Button::new("workspace-name-submit")
                            .primary()
                            .small()
                            .label(match dialog.edit {
                                WorkspaceNameEdit::Create => "Create",
                                WorkspaceNameEdit::CreateAndMove(_) => "Create and move",
                                WorkspaceNameEdit::Rename(_) => "Save",
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_workspace_name(window, cx)
                            })),
                    ),
            );
        backdrop(
            "workspace-name-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, window, cx| this.close_workspace_name(window, cx)),
        )
    }

    pub(super) fn settings_workspaces(&self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let workspaces = self.state.workspaces();
        div()
            .id("settings-workspaces")
            .test_support()
            .flex()
            .flex_col()
            .when(workspaces.is_empty(), |d| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child("No workspaces yet. Create one from the workspace switcher."),
                )
            })
            .children(workspaces.iter().enumerate().map(|(index, workspace)| {
                let id = &workspace.id;
                let rename_id = id.clone();
                let name = workspace.name.clone();
                let delete_id = id.clone();
                let count = self.state.workspace_project_count(id);
                let mut actions = div().flex().flex_wrap().gap_1();
                for (direction, label, destination) in [
                    ("up", "Move up", index.checked_sub(1)),
                    (
                        "down",
                        "Move down",
                        (index + 1 < workspaces.len()).then_some(index + 1),
                    ),
                ] {
                    let id = id.clone();
                    actions = actions.child(
                        Button::new(SharedString::from(format!("workspace-{direction}-{id}")))
                            .ghost()
                            .small()
                            .label(label)
                            .disabled(destination.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(destination) = destination {
                                    this.edit_workspaces(
                                        |state| state.reorder_workspace(&id, destination),
                                        cx,
                                    );
                                }
                            })),
                    );
                }
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .border_b_1()
                    .border_color(tokens.border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().child(workspace.name.clone()))
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                if count == 1 {
                                    "1 project".into()
                                } else {
                                    format!("{count} projects")
                                },
                            )),
                    )
                    .child(
                        actions
                            .child(
                                Button::new(SharedString::from(format!("workspace-rename-{id}")))
                                    .ghost()
                                    .small()
                                    .label("Rename")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_workspace_name(
                                            WorkspaceNameEdit::Rename(rename_id.clone()),
                                            &name,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("workspace-delete-{id}")))
                                    .ghost()
                                    .small()
                                    .label("Delete")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.ask_delete_workspace(&delete_id, cx)
                                    })),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn ask_delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        let prompt = self
            .state
            .workspaces()
            .iter()
            .find(|workspace| workspace.id == id)
            .map(|workspace| Confirmation {
                title: format!(r#"Delete workspace "{}"?"#, workspace.name),
                detail: vec![
                    "Projects in this workspace will be kept and become unassigned.".into(),
                ],
                confirm_label: "Delete workspace".into(),
                action: ConfirmedAction::DeleteWorkspace(id.to_owned()),
                destructive: true,
            });
        self.show_confirm(prompt, cx);
    }
}

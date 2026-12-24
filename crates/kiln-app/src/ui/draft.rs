//! The new-thread page: what T3 shows before a thread exists. A heading, the composer, and
//! under it the pickers that decide where the thread will live (machine, workspace, base
//! branch) and how it runs. Sending creates the thread.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::composer::runtime_mode_button;
use super::sidebar::TITLEBAR_HEIGHT;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::{EnvironmentId, WorkspaceMode};
use crate::theme::ActiveTokens as _;

pub(super) struct DraftBranchInput {
    input: Entity<InputState>,
    model_value: String,
    _subscription: Subscription,
}

impl Workspace {
    /// Switches the draft to the same project on another machine.
    pub(super) fn pick_draft_machine(
        &mut self,
        environment: &EnvironmentId,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.set_draft_machine(environment);
        self.execute(command);
        cx.notify();
    }

    pub(super) fn pick_draft_workspace(&mut self, mode: WorkspaceMode, cx: &mut Context<Self>) {
        self.state.set_draft_workspace(mode);
        cx.notify();
    }

    pub(super) fn render_draft_page(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        let entity = cx.entity().downgrade();
        let Some(draft) = self.state.new_thread_draft().cloned() else {
            return div();
        };
        let project_name = draft
            .project_id
            .as_ref()
            .and_then(|id| self.state.project(id))
            .map(|p| p.name.clone());
        let heading = match &project_name {
            Some(name) => format!("What should we build in {name}?"),
            None => "What should we build?".to_owned(),
        };
        let can_leave_project = project_name.is_some() && self.state.no_project_target().is_some();

        // Machine.
        let machines = self.state.draft_machines();
        let machine_label = machines
            .iter()
            .find(|m| m.selected)
            .map_or_else(|| "Machine".to_owned(), |m| m.label.clone());
        let machine_picker = Button::new("draft-machine")
            .ghost()
            .small()
            .icon(IconName::Laptop)
            .label(machine_label)
            .dropdown_caret(machines.len() > 1)
            .disabled(machines.len() < 2)
            .dropdown_menu({
                let entity = entity.clone();
                move |mut menu, _, _| {
                    for machine in &machines {
                        let (id, entity) = (machine.environment_id.clone(), entity.clone());
                        let label = match &machine.path {
                            Some(path) => format!("{} · {path}", machine.label),
                            None => machine.label.clone(),
                        };
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .checked(machine.selected)
                                .on_click(move |_, _, cx| {
                                    let id = id.clone();
                                    let _ = entity
                                        .update(cx, |this, cx| this.pick_draft_machine(&id, cx));
                                }),
                        );
                    }
                    menu
                }
            });

        // Workspace.
        let options = self.state.draft_workspace_options();
        let workspace_picker = (!options.is_empty()).then(|| {
            let current = options.iter().find(|o| o.selected).cloned();
            Button::new("draft-workspace")
                .ghost()
                .small()
                .icon(match draft.workspace {
                    WorkspaceMode::CurrentCheckout => IconName::Folder,
                    WorkspaceMode::NewWorktree => IconName::FolderGit2,
                    WorkspaceMode::PreviousWorktree | WorkspaceMode::ExistingWorktree => {
                        IconName::FolderGit
                    }
                })
                .when_some(draft.existing_worktree.as_ref(), |button, pick| {
                    let folder = crate::model::projects::project_title(&pick.path);
                    let label = format!("Worktree · {folder}");
                    button
                        .accessibility_label(label.clone())
                        .child(div().min_w_0().max_w(px(144.)).truncate().child(label))
                })
                .when(draft.existing_worktree.is_none(), |button| {
                    button.label(current.map_or_else(String::new, |o| o.label))
                })
                .dropdown_caret(true)
                .dropdown_menu({
                    let entity = entity.clone();
                    move |mut menu, _, _| {
                        menu = menu.label("Workspace");
                        for option in &options {
                            let (mode, entity) = (option.mode, entity.clone());
                            if mode == WorkspaceMode::ExistingWorktree {
                                let activate =
                                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                                        let _ = entity.update(cx, |this, cx| {
                                            this.open_worktree_picker(window, cx)
                                        });
                                    };
                                let click = activate.clone();
                                menu = menu.item(
                                    PopupMenuItem::element(move |_, _| {
                                        div()
                                            .id("draft-existing-worktree")
                                            .test_support()
                                            .role(gpui::Role::MenuItem)
                                            .aria_label("Existing worktree…")
                                            .on_click(click.clone())
                                            .child("Existing worktree…")
                                    })
                                    .checked(option.selected)
                                    .on_click(activate),
                                );
                                continue;
                            }
                            let label = match &option.detail {
                                Some(detail) => format!("{} · {detail}", option.label),
                                None => option.label.clone(),
                            };
                            menu = menu.item(
                                PopupMenuItem::new(label).checked(option.selected).on_click(
                                    move |_, _, cx| {
                                        let _ = entity.update(cx, |this, cx| {
                                            this.pick_draft_workspace(mode, cx)
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }
                })
        });

        // Base branch (or the checked-out branch, read-only).
        let branch_picker = self.state.draft_branch_picker().map(|branch| {
            let button = Button::new("draft-branch")
                .ghost()
                .small()
                .icon(IconName::GitBranch)
                .label(branch.label.clone());
            if !branch.editable {
                return button.disabled(true).into_any_element();
            }
            button
                .dropdown_caret(true)
                .on_click(cx.listener(|this, _, window, cx| this.open_branch_picker(window, cx)))
                .into_any_element()
        });

        let error = self
            .state
            .draft_worktree_validation_error()
            .map(str::to_owned)
            .or_else(|| self.state.draft_surface_problem().map(str::to_owned))
            .or(draft.error);
        let branch_name = self.render_draft_branch_name(window, cx);
        let mode_picker = runtime_mode_button(draft.runtime_mode, entity);

        let pickers = div()
            .id("draft-pickers")
            .test_support()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .w_full()
            .max_w(px(CONTENT_MAX_WIDTH))
            .px_6()
            .child(machine_picker)
            .children(workspace_picker)
            .child(div().flex_1())
            .children(branch_picker)
            .children(branch_name)
            .child(mode_picker);

        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(TITLEBAR_HEIGHT))
            .px_4()
            .border_b_1()
            .border_color(tokens.border)
            .text_sm()
            .when_some(project_name.clone(), |d, name| {
                d.child(Icon::new(IconName::Folder).xsmall())
                    .child(name)
                    .child(div().text_color(tokens.muted_foreground).child("/"))
            })
            .child(div().font_weight(FontWeight::SEMIBOLD).child("New thread"));
        let header = self.main_title_strip(header, cx);

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(tokens.background)
            .child(header)
            .child(
                div()
                    .id("new-thread-page")
                    .test_support()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .pb(px(80.))
                    .child(
                        div()
                            .id("draft-heading")
                            .test_support()
                            .text_size(px(24.))
                            .pb_1()
                            .child(heading),
                    )
                    .child(if can_leave_project {
                        div()
                            .id("draft-no-project")
                            .test_support()
                            .pb_4()
                            .text_sm()
                            .text_color(tokens.muted_foreground)
                            .cursor_pointer()
                            .hover(|s| s.text_color(tokens.foreground))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_no_project_draft(window, cx)
                            }))
                            .child("or start without a project")
                            .into_any_element()
                    } else {
                        div().pb_4().into_any_element()
                    })
                    .child(self.render_composer(window, cx))
                    .child(pickers)
                    .when_some(error, |d, message| {
                        d.child(
                            div()
                                .id("draft-error")
                                .test_support()
                                .w_full()
                                .max_w(px(CONTENT_MAX_WIDTH))
                                .px_6()
                                .pt_2()
                                .text_sm()
                                .text_color(tokens.error)
                                .child(message),
                        )
                    }),
            )
    }

    fn render_draft_branch_name(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !self.state.draft_branch_name_applies() {
            self.draft_branch_input = None;
            return None;
        }
        let draft = self.state.new_thread_draft()?;
        let field = self.draft_branch_input.get_or_insert_with(|| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Branch name (auto)")
                    .default_value(draft.branch_name.clone())
            });
            let subscription =
                cx.subscribe_in(
                    &input,
                    window,
                    |this, input, event, window, cx| match event {
                        InputEvent::Change => {
                            this.state.set_draft_branch_name(&input.read(cx).value());
                            cx.notify();
                        }
                        InputEvent::PressEnter {
                            shift: false,
                            secondary,
                        } => {
                            this.submit_composer_with(*secondary, window, cx);
                        }
                        _ => {}
                    },
                );
            DraftBranchInput {
                input,
                model_value: draft.branch_name.clone(),
                _subscription: subscription,
            }
        });
        // Resync on draft changes without overwriting an edit whose Change event is still queued.
        if field.model_value != draft.branch_name {
            field.model_value.clone_from(&draft.branch_name);
            if field.input.read(cx).value().as_ref() != draft.branch_name {
                field.input.update(cx, |input, cx| {
                    input.set_value(draft.branch_name.clone(), window, cx)
                });
            }
        }
        let hint = self
            .state
            .draft_effective_branch_name()
            .filter(|name| name != &draft.branch_name);
        let tokens = *cx.tokens();
        Some(
            div()
                .id("draft-branch-name")
                .test_support()
                .flex()
                .flex_col()
                .w(px(150.))
                .child(
                    Input::new(&field.input)
                        .small()
                        .aria_label("New branch name")
                        .readonly(draft.launching.is_some()),
                )
                .when_some(hint, |d, name| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .truncate()
                            .child(format!("Will create {name}")),
                    )
                }),
        )
    }
}

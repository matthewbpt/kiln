//! The new-thread page: what T3 shows before a thread exists. A heading, the composer, and
//! under it the pickers that decide where the thread will live (machine, workspace, base
//! branch) and how it runs. Sending creates the thread.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::composer::runtime_mode_button;
use super::sidebar::TITLEBAR_HEIGHT;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::{DraftTarget, EnvironmentId, WorkspaceMode};
use crate::theme::ActiveTokens as _;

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

    /// "or start without a project": the same machine's "No project".
    pub(super) fn draft_without_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(environment) = self.state.no_project_target() {
            self.start_draft_for(DraftTarget::NoProject(environment), window, cx);
        }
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
                        menu = menu.item(
                            PopupMenuItem::new(machine.label.clone())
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
                    WorkspaceMode::PreviousWorktree => IconName::FolderGit,
                })
                .label(current.map_or_else(String::new, |o| o.label))
                .dropdown_caret(true)
                .dropdown_menu({
                    let entity = entity.clone();
                    move |mut menu, _, _| {
                        menu = menu.label("Workspace");
                        for option in &options {
                            let (mode, entity) = (option.mode, entity.clone());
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
                .dropdown_menu({
                    let entity = entity.clone();
                    move |mut menu, _, _| {
                        for choice in &branch.choices {
                            let (name, entity) = (choice.name.clone(), entity.clone());
                            menu = menu.item(
                                PopupMenuItem::new(choice.name.clone())
                                    .checked(choice.selected)
                                    .on_click(move |_, _, cx| {
                                        let name = name.clone();
                                        let _ = entity.update(cx, |this, cx| {
                                            this.state.set_draft_base_branch(&name);
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                        menu = menu.separator();
                        let on = branch.start_from_origin;
                        let entity = entity.clone();
                        menu.item(
                            PopupMenuItem::new("Start from origin")
                                .checked(on)
                                .on_click(move |_, _, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        this.state.set_draft_start_from_origin(!on);
                                        cx.notify();
                                    });
                                }),
                        )
                    }
                })
                .into_any_element()
        });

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
            .window_control_area(WindowControlArea::Drag)
            .when_some(project_name.clone(), |d, name| {
                d.child(Icon::new(IconName::Folder).xsmall())
                    .child(name)
                    .child(div().text_color(tokens.muted_foreground).child("/"))
            })
            .child(div().font_weight(FontWeight::SEMIBOLD).child("New thread"));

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
                                this.draft_without_project(window, cx)
                            }))
                            .child("or start without a project")
                            .into_any_element()
                    } else {
                        div().pb_4().into_any_element()
                    })
                    .child(self.render_composer(window, cx))
                    .child(pickers)
                    .when_some(draft.error.clone(), |d, message| {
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
}

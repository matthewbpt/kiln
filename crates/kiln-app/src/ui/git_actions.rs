//! Git actions in the thread header, as T3's `GitActionsControl` has them: a split button whose
//! main click does the next sensible step (commit, push, open a pull request) and whose menu
//! offers each step alone; a commit dialog (files, message, "on new branch"); the default-branch
//! confirmation; and a strip under the header that shows a running action and then its outcome.
//! The rules are in [`crate::model::git_actions`].

use std::collections::HashSet;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::git_actions as rules;
use crate::model::{Cta, GitAction, Quick, RunRequest, ThreadId};
use crate::theme::{ActiveTokens as _, Tokens};

/// The commit dialog (T3's "Commit changes").
pub(super) struct CommitDialog {
    thread: ThreadId,
    message: Entity<TextareaState>,
    /// Files the user took out of the commit.
    excluded: HashSet<String>,
}

/// The default-branch confirmation: the action waits for the user's choice.
pub(super) struct DefaultBranchConfirm {
    thread: ThreadId,
    request: RunRequest,
    branch: String,
    includes_commit: bool,
}

impl Workspace {
    /// Reads the selected thread's folder status again.
    pub(super) fn refresh_git_status(&mut self) {
        if let Some(thread) = self.state.selected().cloned() {
            self.refresh_git_status_of(&thread);
        }
    }

    pub(super) fn refresh_git_status_of(&mut self, thread: &ThreadId) {
        let command = self.state.load_git_status(thread);
        self.execute(command);
    }

    /// The header's Git actions: `None` outside a repository (or before the first status).
    pub(super) fn git_actions_control(
        &mut self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let git = self.state.git(thread)?;
        let status = git.status.as_ref().filter(|s| s.is_repo)?;
        let busy = git.busy();
        let quick = rules::quick_action(status, busy);
        let items = rules::menu_items(status, busy);
        let entity = cx.entity().downgrade();
        let id = thread.clone();

        let (label, hint) = match &quick {
            Quick::Hint { label, hint } => (label.clone(), Some(hint.clone())),
            other => (other.label().to_owned(), None),
        };
        let disabled = quick.is_disabled();
        let main = Button::new("git-quick-action")
            .outline()
            .small()
            .label(label)
            .disabled(disabled)
            .when_some(hint, |b, hint| b.tooltip(hint))
            .on_click({
                let id = id.clone();
                cx.listener(move |this, _, window, cx| {
                    this.run_quick(&id, quick.clone(), window, cx)
                })
            });
        let menu = Button::new("git-actions-menu")
            .outline()
            .small()
            .icon(IconName::ChevronDown)
            .disabled(busy)
            .dropdown_menu({
                let entity = entity.clone();
                let id = id.clone();
                move |mut menu, _, _| {
                    for item in &items {
                        let (entity, id) = (entity.clone(), id.clone());
                        let action = item.action();
                        let commit_dialog = item.kind == rules::MenuKind::Commit;
                        menu = menu.item(
                            PopupMenuItem::new(item.label.clone())
                                .disabled(item.disabled)
                                .on_click(move |_, window, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        if commit_dialog {
                                            this.open_commit_dialog(&id, window, cx);
                                        } else {
                                            this.start_git_action(
                                                &id,
                                                RunRequest::plain(action),
                                                false,
                                                cx,
                                            );
                                        }
                                    });
                                }),
                        );
                        if let Some(reason) = item.reason.as_ref().filter(|_| item.disabled) {
                            menu = menu.item(PopupMenuItem::label(format!("  {reason}")));
                        }
                    }
                    menu
                }
            });
        Some(
            div()
                .id("git-actions")
                .test_support()
                .flex_none()
                .flex()
                .items_center()
                .text_color(tokens.foreground)
                .child(main)
                .child(menu)
                .into_any_element(),
        )
    }

    /// The button's main click.
    fn run_quick(
        &mut self,
        thread: &ThreadId,
        quick: Quick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match quick {
            Quick::Run {
                action: GitAction::Commit,
                ..
            } => self.open_commit_dialog(thread, window, cx),
            Quick::Run { action, .. } => {
                self.start_git_action(thread, RunRequest::plain(action), false, cx)
            }
            Quick::Pull { .. } => {
                let command = self.state.pull_git_branch(thread);
                self.execute(command);
                cx.notify();
            }
            Quick::Hint { .. } => {}
        }
    }

    /// Starts an action, after asking when it would push to the default branch
    /// (`runGitActionWithToast`).
    pub(super) fn start_git_action(
        &mut self,
        thread: &ThreadId,
        request: RunRequest,
        skip_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(status) = self
            .state
            .git(thread)
            .and_then(|g| g.status.clone())
            .filter(|s| s.is_repo)
        else {
            return;
        };
        let on_default = !request.feature_branch && status.is_default_ref;
        if !skip_prompt
            && rules::requires_default_branch_confirmation(request.action, on_default)
            && let Some(branch) = status.branch.clone()
        {
            let includes_commit =
                request.action.commits() && (status.has_changes() || request.feature_branch);
            self.git_confirm = Some(DefaultBranchConfirm {
                thread: thread.clone(),
                request,
                branch,
                includes_commit,
            });
            cx.notify();
            return;
        }
        let command = self.state.run_git_action(thread, request);
        self.execute(command);
        cx.notify();
    }

    /// For the screenshot example: `commit` opens the commit dialog, `confirm:ACTION` the
    /// default-branch question, `run:ACTION` runs an action (`commit`, `push`, `create_pr`,
    /// `commit_push`, `commit_push_pr`).
    pub fn git_for_screenshot(&mut self, what: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        match what.split_once(':') {
            None if what == "commit" => self.open_commit_dialog(&thread, window, cx),
            Some(("confirm", action)) => {
                let Some(action) = GitAction::from_wire(action) else {
                    return;
                };
                self.git_confirm = Some(DefaultBranchConfirm {
                    thread,
                    request: RunRequest::plain(action),
                    branch: "main".into(),
                    includes_commit: action.commits(),
                });
                cx.notify();
            }
            Some(("run", action)) => {
                if let Some(action) = GitAction::from_wire(action) {
                    self.start_git_action(&thread, RunRequest::plain(action), true, cx);
                }
            }
            _ => {}
        }
    }

    // ---- the commit dialog ------------------------------------------------------------

    pub(super) fn open_commit_dialog(
        &mut self,
        thread: &ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette = None;
        self.confirm = None;
        let message = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 6)
                .placeholder("Leave empty to auto-generate")
        });
        message.focus_handle(cx).focus(window, cx);
        self.git_commit = Some(CommitDialog {
            thread: thread.clone(),
            message,
            excluded: HashSet::new(),
        });
        // The file list is read fresh: the agent may have been editing.
        self.refresh_git_status_of(thread);
        cx.notify();
    }

    pub(super) fn close_commit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_commit.take().is_some() {
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    fn toggle_commit_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Some(dialog) = &mut self.git_commit
            && !dialog.excluded.remove(path)
        {
            dialog.excluded.insert(path.to_owned());
        }
        cx.notify();
    }

    fn submit_commit_dialog(
        &mut self,
        feature_branch: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = &self.git_commit else {
            return;
        };
        let thread = dialog.thread.clone();
        let message = dialog.message.read(cx).value().trim().to_owned();
        let files = self
            .state
            .git(&thread)
            .and_then(|g| g.status.as_ref())
            .map(|s| s.files.clone())
            .unwrap_or_default();
        let selected: Vec<String> = files
            .iter()
            .filter(|f| !dialog.excluded.contains(&f.path))
            .map(|f| f.path.clone())
            .collect();
        if selected.is_empty() {
            return;
        }
        // Every file selected: no list, so the server commits everything (also what appears
        // in the meantime).
        let file_paths = (selected.len() != files.len()).then_some(selected);
        self.git_commit = None;
        self.focus.focus(window, cx);
        let request = RunRequest {
            action: GitAction::Commit,
            commit_message: (!message.is_empty()).then_some(message),
            feature_branch,
            file_paths,
        };
        self.start_git_action(&thread, request, feature_branch, cx);
    }

    pub(super) fn render_git_commit(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let dialog = self.git_commit.as_ref().expect("dialog is open");
        let thread = dialog.thread.clone();
        let status = self
            .state
            .git(&thread)
            .and_then(|g| g.status.clone())
            .unwrap_or_default();
        let folder = self
            .state
            .thread(&thread)
            .and_then(|t| {
                t.worktree_path.clone().or_else(|| {
                    self.state
                        .project(&t.project_id)
                        .map(|p| p.workspace_root.clone())
                })
            })
            .map(|path| path.rsplit('/').next().unwrap_or(&path).to_owned())
            .unwrap_or_default();
        let selected: Vec<&rules::GitFile> = status
            .files
            .iter()
            .filter(|f| !dialog.excluded.contains(&f.path))
            .collect();
        let none_selected = selected.is_empty();
        let (added, removed) = selected
            .iter()
            .fold((0, 0), |(a, d), f| (a + f.insertions, d + f.deletions));
        let row = |label: &'static str, value: AnyElement| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(div().text_color(tokens.muted_foreground).child(label))
                .child(value)
        };
        let files = status.files.iter().enumerate().map(|(ix, file)| {
            let included = !dialog.excluded.contains(&file.path);
            let path = file.path.clone();
            div()
                .id(("git-commit-file", ix))
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(tokens.accent))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_commit_file(&path, cx)))
                .child(
                    div()
                        .flex_none()
                        .size_4()
                        .rounded_sm()
                        .border_1()
                        .border_color(tokens.border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(included, |d| {
                            d.bg(tokens.primary)
                                .text_color(tokens.primary_foreground)
                                .child(Icon::new(IconName::Check).size_3())
                        }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family("monospace")
                        .text_xs()
                        .when(!included, |d| d.text_color(tokens.muted_foreground))
                        .child(file.path.clone()),
                )
                .child(
                    div().flex_none().font_family("monospace").text_xs().child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_color(tokens.success_foreground)
                                    .child(format!("+{}", file.insertions)),
                            )
                            .child(
                                div()
                                    .text_color(tokens.error_foreground)
                                    .child(format!("-{}", file.deletions)),
                            ),
                    ),
                )
        });
        let branch_value = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div().font_weight(FontWeight::MEDIUM).child(
                    status
                        .branch
                        .clone()
                        .unwrap_or_else(|| "(detached HEAD)".into()),
                ),
            )
            .when(status.is_default_ref, |d| {
                d.child(
                    div()
                        .text_color(tokens.warning_foreground)
                        .child("Default branch"),
                )
            })
            .into_any_element();
        let card = div()
            .id("git-commit-dialog")
            .test_support()
            .key_context("GitCommitDialog")
            .flex()
            .flex_col()
            .gap_3()
            .w(px(520.))
            .p_4()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Commit changes"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(tokens.muted_foreground)
                            .child("Review and confirm your commit. Leave the message empty to have one written."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_lg()
                    .bg(tokens.muted)
                    .text_sm()
                    .child(row("Folder", div().truncate().font_weight(FontWeight::MEDIUM).child(folder).into_any_element()))
                    .child(row("Branch", branch_value))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_color(tokens.muted_foreground)
                                    .child("Files")
                                    .child(format!(
                                        "{} of {} selected",
                                        selected.len(),
                                        status.files.len()
                                    )),
                            )
                            .child(
                                div()
                                    .id("git-commit-files")
                                    .max_h(px(180.))
                                    .overflow_y_scroll()
                                    .flex()
                                    .flex_col()
                                    .children(files),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap_1()
                                    .font_family("monospace")
                                    .text_xs()
                                    .child(
                                        div()
                                            .text_color(tokens.success_foreground)
                                            .child(format!("+{added}")),
                                    )
                                    .child(div().text_color(tokens.muted_foreground).child("/"))
                                    .child(
                                        div()
                                            .text_color(tokens.error_foreground)
                                            .child(format!("-{removed}")),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Commit message (optional)"),
                    )
                    .child(Textarea::new(&dialog.message)),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("git-commit-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_commit_dialog(window, cx)
                            })),
                    )
                    .child(
                        Button::new("git-commit-branch")
                            .outline()
                            .small()
                            .label("Commit on new branch")
                            .disabled(none_selected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_commit_dialog(true, window, cx)
                            })),
                    )
                    .child(
                        Button::new("git-commit-submit")
                            .primary()
                            .small()
                            .label("Commit")
                            .disabled(none_selected)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_commit_dialog(false, window, cx)
                            })),
                    ),
            );
        backdrop(
            "git-commit-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, window, cx| this.close_commit_dialog(window, cx)),
        )
    }

    // ---- the default-branch confirmation -------------------------------------------------

    fn close_git_confirm(&mut self, cx: &mut Context<Self>) {
        if self.git_confirm.take().is_some() {
            cx.notify();
        }
    }

    /// "Continue on main", or the same action on a new feature branch.
    fn continue_git_confirm(&mut self, feature_branch: bool, cx: &mut Context<Self>) {
        let Some(pending) = self.git_confirm.take() else {
            return;
        };
        let request = RunRequest {
            feature_branch,
            ..pending.request
        };
        self.start_git_action(&pending.thread, request, true, cx);
    }

    pub(super) fn render_git_confirm(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let pending = self.git_confirm.as_ref().expect("dialog is open");
        let status = self
            .state
            .git(&pending.thread)
            .and_then(|g| g.status.clone())
            .unwrap_or_default();
        let copy = rules::default_branch_copy(
            pending.request.action,
            &pending.branch,
            pending.includes_commit,
            status.github,
        );
        let unavailable = rules::feature_branch_unavailable(
            pending.request.action,
            &pending.branch,
            status.has_changes(),
        );
        let card = div()
            .id("git-default-branch-dialog")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .w(px(520.))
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
                    .child(copy.title),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child(copy.description),
            )
            .when_some(unavailable.clone(), |d, reason| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(reason),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("git-confirm-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.close_git_confirm(cx))),
                    )
                    .child(
                        Button::new("git-confirm-branch")
                            .outline()
                            .small()
                            .label("Abort and checkout a feature branch")
                            .disabled(unavailable.is_some())
                            .on_click(
                                cx.listener(|this, _, _, cx| this.continue_git_confirm(true, cx)),
                            ),
                    )
                    .child(
                        Button::new("git-confirm-continue")
                            .primary()
                            .small()
                            .label(copy.continue_label)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.continue_git_confirm(false, cx)),
                            ),
                    ),
            );
        backdrop(
            "git-confirm-backdrop",
            px(120.),
            card,
            cx.listener(|this, _, _, cx| this.close_git_confirm(cx)),
        )
    }

    // ---- progress and outcome -----------------------------------------------------------

    /// A strip under the header: what the running action is doing, or how the last one ended.
    pub(super) fn git_notice_strip(
        &mut self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let git = self.state.git(thread)?;
        let strip = div()
            .id("git-notice")
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_4()
            .py_1()
            .text_sm()
            .border_b_1()
            .border_color(tokens.border);
        if let Some(running) = &git.running {
            return Some(
                strip
                    .bg(tokens.muted)
                    .child(Spinner::new().small())
                    .child(div().child(running.label.clone()))
                    .when_some(running.output.clone(), |d, output| {
                        d.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family("monospace")
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(output),
                        )
                    })
                    .into_any_element(),
            );
        }
        let notice = git.notice.clone()?;
        let id = thread.clone();
        let dismiss_id = thread.clone();
        let cta = match notice.cta.clone() {
            Cta::None => None,
            Cta::OpenPullRequest { label, url } => Some(
                Button::new("git-notice-cta")
                    .outline()
                    .small()
                    .label(label)
                    .on_click(move |_, _, cx| cx.open_url(&url))
                    .into_any_element(),
            ),
            Cta::Run { label, action } => Some(
                Button::new("git-notice-cta")
                    .outline()
                    .small()
                    .label(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.state.dismiss_git_notice(&id);
                        if action == GitAction::Commit {
                            this.open_commit_dialog(&id, window, cx);
                        } else {
                            this.start_git_action(&id, RunRequest::plain(action), false, cx);
                        }
                    }))
                    .into_any_element(),
            ),
        };
        let (failed, description) = (notice.failed, notice.description.clone());
        Some(
            strip
                .when(notice.failed, |d| {
                    d.bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                })
                .when(!notice.failed, |d| d.bg(tokens.muted))
                .child(div().font_weight(FontWeight::MEDIUM).child(notice.title))
                .when_some(description.clone(), |d, text| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(if failed {
                                tokens.error_foreground
                            } else {
                                tokens.muted_foreground
                            })
                            .child(text),
                    )
                })
                .when(description.is_none(), |d| d.child(div().flex_1()))
                .children(cta)
                .child(
                    div()
                        .id("git-notice-dismiss")
                        .test_support()
                        .flex_none()
                        .cursor_pointer()
                        .p_1()
                        .rounded_md()
                        .hover(|s| s.bg(tokens.accent))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.dismiss_git_notice(&dismiss_id);
                            cx.notify();
                        }))
                        .child(Icon::new(IconName::Close).small()),
                )
                .into_any_element(),
        )
    }
}

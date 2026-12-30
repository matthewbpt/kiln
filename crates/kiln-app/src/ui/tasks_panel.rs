//! The Subagents view of the right panel, including descendants of the selected thread’s agents.
//!
//! Tasks are not in the thread list (T3 keeps them inside their parent). This is where they are
//! found and opened: each row names the task, the model it runs on, the machine and how far it
//! got, and clicking one opens it: its thread in the main view; a task on another machine as a
//! read-only thread through the link (`ui/linked.rs`); a native subagent with no thread of its
//! own as a detail pane here, what T3 shows on hovering its card in the transcript and more.

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::diff_panel::centered;
use super::right_panel::TOOLBAR_HEIGHT;
use crate::model::{
    PanelView, RemoteOpening, Task, TaskCounts, TaskStatus, ThreadId, compact_duration,
    detail_preview, elapsed_label, summarize_tasks,
};
use crate::theme::Tokens;

fn status_color(status: TaskStatus, tokens: &Tokens) -> Hsla {
    match status {
        status if status.is_active() => tokens.info,
        TaskStatus::Done => tokens.success,
        TaskStatus::Failed => tokens.error_foreground,
        TaskStatus::Idle => tokens.muted_foreground.opacity(0.5),
        _ => tokens.muted_foreground.opacity(0.6),
    }
}

/// "Claude · Opus 5.5 · Mac": what runs the task and where.
fn task_detail(task: &Task) -> String {
    let mut parts = Vec::new();
    if let Some(provider) = task.provider {
        parts.push(provider.label().to_owned());
    }
    if let Some(model) = &task.model_label {
        parts.push(model.clone());
    }
    if let Some(machine) = &task.machine {
        parts.push(machine.clone());
    }
    parts.join(" · ")
}

impl Workspace {
    fn tasks_view_open(&self) -> bool {
        self.state.right_panel().shows_tasks()
    }

    /// The thread header's Tasks button: opens the Tasks view, or closes the panel when it is
    /// already showing it.
    pub(super) fn toggle_tasks(&mut self, cx: &mut Context<Self>) {
        self.toggle_view(PanelView::Tasks, cx);
    }

    /// Whether clicking the task does anything.
    fn task_opens(task: &Task) -> bool {
        task.child.is_some() || task.remote.is_some() || task.detail.is_some()
    }

    /// Opens a task: its thread in the main view, a task on another machine through the link
    /// (or in place when this client is connected there), else its detail pane.
    fn open_task(
        &mut self,
        parent: &ThreadId,
        task: &Task,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(child) = &task.child {
            self.select_thread(child, window, cx);
        } else if let Some(remote) = &task.remote
            && let Some(opening) = self.state.open_remote_task(parent, remote, &task.title)
        {
            let (RemoteOpening::Direct(thread) | RemoteOpening::Linked(thread)) = opening;
            self.select_thread(&thread, window, cx);
        } else if task.detail.is_some() {
            self.state.open_task_detail(parent, &task.id);
        }
        cx.notify();
    }

    /// Clicks the task `id` of the selected thread, for the screenshot example; the Tasks view
    /// is shown first, so a task with a detail pane is seen as a click on it would show it.
    pub fn open_task_for_screenshot(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(parent) = self.state.selected().cloned() else {
            return;
        };
        let Some(task) = self.state.tasks(&parent).into_iter().find(|t| t.id == id) else {
            return;
        };
        self.show_right_panel(PanelView::Tasks, cx);
        self.open_task(&parent, &task, window, cx);
    }

    /// The Subagents tree and its footer, or the selected agent’s detail pane.
    pub(super) fn render_tasks_view(
        &mut self,
        tasks: &[Task],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement) {
        let Some(thread) = self.state.selected().cloned() else {
            return (
                None,
                centered(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child("Select a thread to see its subagents."),
                    tokens,
                ),
            );
        };
        if let Some(task) = self.state.task_detail_from(&thread, tasks) {
            return self.render_task_detail(&thread, task, tokens, cx);
        }
        let now = chrono::Utc::now();
        let body = if tasks.is_empty() {
            centered(
                div()
                    .id("subagents-empty")
                    .test_support()
                    .text_sm()
                    .text_color(tokens.muted_foreground)
                    .child("No subagents yet"),
                tokens,
            )
        } else {
            let rows = tasks
                .iter()
                .map(|task| self.task_row(&thread, task, now, tokens, cx));
            let footer = summarize_tasks(tasks);
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("tasks-list")
                        .test_support()
                        .role(gpui::Role::List)
                        .aria_label("Subagents")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .p_2()
                        .children(rows),
                )
                .child(
                    div()
                        .id("subagents-footer")
                        .test_support()
                        .role(gpui::Role::Label)
                        .aria_label(footer.clone())
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(TOOLBAR_HEIGHT))
                        .px_3()
                        .border_t_1()
                        .border_color(tokens.border)
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(footer),
                )
                .into_any_element()
        };
        (None, body)
    }

    fn task_row(
        &self,
        parent: &ThreadId,
        task: &Task,
        now: chrono::DateTime<chrono::Utc>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let openable = Self::task_opens(task).then(|| (parent.clone(), task.clone()));
        let row_id = task
            .child
            .as_ref()
            .map_or(task.id.as_str(), ThreadId::as_str);
        let indent = task.depth.min(3) as f32 * 20.;
        let status = task.status_label();
        let elapsed = elapsed_label(task, now);
        let trailing = match elapsed {
            Some(elapsed) if task.status.is_active() || task.status == TaskStatus::Failed => {
                format!("{status} · {elapsed}")
            }
            Some(elapsed) => elapsed,
            None => status.to_owned(),
        };
        let trailing_color = if task.status.is_active() || task.status == TaskStatus::Failed {
            status_color(task.status, tokens)
        } else {
            tokens.muted_foreground
        };
        let preview = task.detail.as_ref().and_then(|detail| {
            detail_preview(
                task.status,
                detail.result.as_deref(),
                detail.progress.as_deref(),
            )
        });
        let age = (!task.status.is_active() && task.status != TaskStatus::Idle)
            .then_some(task.tree.updated_at)
            .flatten()
            .map(|at| {
                let seconds = (now - at).num_seconds().max(0);
                if seconds >= 86_400 {
                    format!("{}d ago", seconds / 86_400)
                } else {
                    format!("{} ago", compact_duration(seconds))
                }
            });
        let remote_badge = match &task.remote {
            Some(remote) => Some(task.machine.as_deref().unwrap_or(&remote.environment_id)),
            None => task
                .child
                .as_ref()
                .and_then(|id| self.state.thread(id))
                .filter(|shell| shell.lineage.delegated_from.is_some())
                .and(task.machine.as_deref()),
        }
        .map(|machine| format!("on {machine}"));
        div()
            .id(SharedString::from(format!("task-{row_id}")))
            .test_support()
            .relative()
            .flex()
            .items_start()
            .gap_2()
            .pl(px(8. + indent))
            .pr_2()
            .py_2()
            .rounded_md()
            .when(task.depth > 0, |row| {
                row.child(
                    div()
                        .absolute()
                        .left(px(indent - 7.))
                        .top_0()
                        .w(px(10.))
                        .h(px(20.))
                        .border_l_1()
                        .border_b_1()
                        .border_color(tokens.border),
                )
            })
            .when_some(openable, |d, (parent, task)| {
                d.role(gpui::Role::Button)
                    .aria_label(format!("Open {}, {status}", task.title))
                    .tab_index(0)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent))
                    .focus_visible(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_task(&parent, &task, window, cx)
                    }))
            })
            .child(
                div()
                    .id(SharedString::from(format!("task-avatar-{row_id}")))
                    .test_support()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .rounded_full()
                    .border_1()
                    .border_color(tokens.border)
                    .bg(tokens.muted)
                    .child(super::model_picker::provider_mark(
                        task.provider,
                        px(14.),
                        tokens.foreground,
                    ))
                    .child(
                        div()
                            .absolute()
                            .bottom(px(-1.))
                            .right(px(-1.))
                            .size(px(8.))
                            .rounded_full()
                            .border_1()
                            .border_color(tokens.background)
                            .bg(status_color(task.status, tokens)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(task.title.clone()),
                            )
                            .when(task.child_count > 0, |line| {
                                line.child(
                                    div()
                                        .id(SharedString::from(format!("task-children-{row_id}")))
                                        .test_support()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(tokens.muted_foreground)
                                        .child(
                                            Icon::new(gpui_kit::assets::IconName::GitFork).xsmall(),
                                        )
                                        .child(task.child_count.to_string()),
                                )
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(trailing_color)
                                    .child(trailing),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .children(task.model_label.clone().map(|model| {
                                div()
                                    .id(SharedString::from(format!("task-model-{row_id}")))
                                    .test_support()
                                    .role(gpui::Role::Label)
                                    .aria_label(model.clone())
                                    .flex_none()
                                    .max_w(px(140.))
                                    .truncate()
                                    .child(model)
                            }))
                            .children(task.tree.branch.clone().map(|branch| {
                                div()
                                    .max_w(px(95.))
                                    .truncate()
                                    .rounded_sm()
                                    .px_1()
                                    .bg(tokens.muted)
                                    .child(branch)
                            }))
                            .children(remote_badge.map(|badge| {
                                div()
                                    .max_w(px(110.))
                                    .truncate()
                                    .rounded_sm()
                                    .px_1()
                                    .bg(tokens.muted)
                                    .child(badge)
                            }))
                            .child(div().flex_1().min_w_0().truncate().children(preview.map(
                                |preview| {
                                    if task.model_label.is_some()
                                        || task.tree.branch.is_some()
                                        || task.remote.is_some()
                                    {
                                        format!("· {preview}")
                                    } else {
                                        preview
                                    }
                                },
                            )))
                            .children(age.map(|age| div().flex_none().child(age))),
                    ),
            )
            .into_any_element()
    }

    /// The thread header's Tasks button, with how many tasks are still going.
    pub(super) fn tasks_button(
        &self,
        counts: TaskCounts,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let TaskCounts {
            total,
            active: working,
        } = counts;
        if total == 0 && !self.tasks_view_open() {
            return None;
        }
        let active = self.tasks_view_open();
        Some(
            div()
                .id("toggle-tasks")
                .test_support()
                .role(gpui::Role::Button)
                .aria_label("Subagents")
                .tab_index(0)
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .text_color(if working > 0 {
                    tokens.info
                } else {
                    tokens.muted_foreground
                })
                .when(active, |d| d.bg(tokens.accent))
                .hover(|s| s.bg(tokens.accent))
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new("Subagents").build(window, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| this.toggle_tasks(cx)))
                .child(Icon::new(IconName::Bot).small())
                .child(if working > 0 {
                    format!("{working} working")
                } else {
                    format!("{total} subagent{}", if total == 1 { "" } else { "s" })
                })
                .into_any_element(),
        )
    }

    /// For a task or subagent: a way back to the thread that started it.
    pub(super) fn back_to_parent(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parent = self.state.task_parent(thread)?;
        let parent_id = parent.id.clone();
        let title = parent.title.clone();
        Some(
            div()
                .id("back-to-parent")
                .test_support()
                .role(gpui::Role::Button)
                .aria_label(format!("Back to {title}"))
                .tab_index(0)
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .max_w(px(220.))
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .hover(|s| s.bg(tokens.accent))
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(
                        "Back to the thread that started this task",
                    )
                    .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_thread(&parent_id, window, cx);
                    cx.notify();
                }))
                .child(Icon::new(IconName::ArrowLeft).small())
                .child(div().truncate().child(title))
                .into_any_element(),
        )
    }
}

impl Workspace {
    /// A task's detail pane, for a task with no thread to open (T3's subagent card and its hover
    /// card): what it is, how it is going, and what it said, in full.
    fn render_task_detail(
        &mut self,
        parent: &ThreadId,
        task: &Task,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement) {
        let color = status_color(task.status, tokens);
        let detail = task.detail.clone().unwrap_or_default();
        let back_to = parent.clone();
        let toolbar = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(TOOLBAR_HEIGHT))
            .px_2()
            .border_b_1()
            .border_color(tokens.border)
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(
                div()
                    .id("task-detail-back")
                    .test_support()
                    .role(gpui::Role::Button)
                    .aria_label("Back to Subagents")
                    .tab_index(0)
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.close_task_detail(&back_to);
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::ArrowLeft).small())
                    .child("Subagents"),
            );
        let origin = if task.native {
            "Started by the provider's own subagent tool"
        } else if task.remote.is_some() {
            "Delegated to another machine"
        } else {
            "Delegated task"
        };
        let preview = detail_preview(
            task.status,
            detail.result.as_deref(),
            detail.progress.as_deref(),
        );
        let facts = [
            Some(("Status", task.status.label().to_owned())),
            elapsed_label(task, chrono::Utc::now()).map(|elapsed| ("Time", elapsed)),
            Some(("Model", task_detail(task))).filter(|(_, text)| !text.is_empty()),
            Some(("Origin", origin.to_owned())),
        ];
        let section = |label: &'static str, text: String| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(tokens.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("task-detail-{label}")))
                        .test_support()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(tokens.border)
                        .bg(tokens.muted.opacity(0.4))
                        .text_xs()
                        .line_height(px(18.))
                        .child(text),
                )
        };
        let body = div()
            .id("task-detail")
            .test_support()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(task.title.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(facts.into_iter().flatten().map(|(label, value)| {
                        div()
                            .flex()
                            .gap_2()
                            .text_xs()
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(52.))
                                    .text_color(tokens.muted_foreground)
                                    .child(label),
                            )
                            .child(div().flex_1().min_w_0().child(value))
                    })),
            )
            .children(preview.map(|preview| {
                div()
                    .id("task-detail-preview")
                    .test_support()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(preview)
            }))
            .when(!detail.prompt.trim().is_empty(), |d| {
                d.child(section("Prompt", detail.prompt.trim().to_owned()))
            })
            .children(
                detail
                    .progress
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| section("Progress", text.trim().to_owned())),
            )
            .children(
                detail
                    .result
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| section("Result", text.trim().to_owned())),
            );
        (Some(toolbar), body.into_any_element())
    }
}

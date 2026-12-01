//! The Tasks view of the right panel: the tasks and subagents the selected thread started.
//!
//! Tasks are not in the thread list (T3 keeps them inside their parent). This is where they are
//! found and opened: each row names the task, the model it runs on, the machine and how far it
//! got, and clicking one opens its thread in the main view.

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{Workspace, diff_panel};
use crate::model::{Task, TaskStatus, ThreadId};
use crate::theme::{ActiveTokens as _, Tokens};

/// Which view the right panel shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RightView {
    #[default]
    Changes,
    Tasks,
}

fn status_color(status: TaskStatus, tokens: &Tokens) -> Hsla {
    match status {
        TaskStatus::Working => tokens.info,
        TaskStatus::Waiting => tokens.warning_foreground,
        TaskStatus::Done => tokens.success,
        TaskStatus::Failed => tokens.error_foreground,
        TaskStatus::Cancelled => tokens.muted_foreground,
    }
}

/// "Claude · claude-opus-5-5 · Mac": what runs the task and where.
fn task_detail(task: &Task) -> String {
    let mut parts = Vec::new();
    if let Some(provider) = task.provider {
        parts.push(provider.label().to_owned());
    }
    if let Some(model) = &task.model {
        parts.push(model.clone());
    }
    if let Some(machine) = &task.machine {
        parts.push(machine.clone());
    }
    parts.join(" · ")
}

impl Workspace {
    /// Opens the right panel on the Tasks view (scripted setups, screenshots).
    pub fn show_tasks(&mut self, cx: &mut Context<Self>) {
        self.diff_open = true;
        self.right_view = RightView::Tasks;
        cx.notify();
    }

    fn tasks_view_open(&self) -> bool {
        self.diff_open && self.right_view == RightView::Tasks
    }

    /// The thread header's Tasks button: opens the Tasks view, or closes the panel when it is
    /// already showing it.
    pub(super) fn toggle_tasks(&mut self, cx: &mut Context<Self>) {
        if self.tasks_view_open() {
            self.diff_open = false;
        } else {
            self.diff_open = true;
            self.right_view = RightView::Tasks;
        }
        cx.notify();
    }

    /// Switches the open panel between its views.
    pub(super) fn set_right_view(&mut self, view: RightView, cx: &mut Context<Self>) {
        self.right_view = view;
        if view == RightView::Changes {
            self.load_diff();
        }
        cx.notify();
    }

    /// Opens a task's thread in the main view.
    fn open_task(&mut self, child: &ThreadId, window: &mut Window, cx: &mut Context<Self>) {
        self.select_thread(child, window, cx);
        cx.notify();
    }

    pub(super) fn render_tasks_panel(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tokens = *cx.tokens();
        let thread = self.state.selected()?.clone();
        let tasks = self.state.tasks(&thread);
        let working = tasks.iter().filter(|t| t.status.is_active()).count();
        let summary = match (tasks.len(), working) {
            (0, _) => String::new(),
            (n, 0) => format!("{n} task{}", if n == 1 { "" } else { "s" }),
            (n, w) => format!("{n} task{} · {w} working", if n == 1 { "" } else { "s" }),
        };

        let body: AnyElement = if tasks.is_empty() {
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .px_6()
                .text_sm()
                .text_center()
                .text_color(tokens.muted_foreground)
                .child("No tasks yet. Tasks and subagents this thread starts show up here.")
                .into_any_element()
        } else {
            let rows = tasks.iter().map(|task| self.task_row(task, &tokens, cx));
            div()
                .id("tasks-list")
                .test_support()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .p_2()
                .gap_1()
                .children(rows)
                .into_any_element()
        };

        let header = diff_panel::right_panel_header(
            self.right_tabs(working, &tokens, cx),
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(summary),
            cx,
        );
        Some(diff_panel::right_panel_shell(
            self.diff_width,
            header,
            body,
            cx,
        ))
    }

    fn task_row(&self, task: &Task, tokens: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let color = status_color(task.status, tokens);
        let openable = task.child.clone();
        let detail = task_detail(task);
        let kind = match (task.native, &task.remote) {
            (true, _) => Some("Subagent"),
            (false, Some(_)) => Some("Runs on another machine"),
            _ => None,
        };
        div()
            .id(SharedString::from(format!(
                "task-{}",
                task.child
                    .as_ref()
                    .map_or(task.id.as_str(), ThreadId::as_str)
            )))
            .test_support()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .when_some(openable.clone(), |d, _| {
                d.cursor_pointer().hover(|s| s.bg(tokens.accent))
            })
            .when_some(openable, |d, child| {
                d.on_click(
                    cx.listener(move |this, _, window, cx| this.open_task(&child, window, cx)),
                )
            })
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
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(task.title.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(color)
                            .child(task.status.label()),
                    ),
            )
            .child(
                div()
                    .truncate()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(detail),
            )
            .when_some(kind, |d, kind| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(kind),
                )
            })
            .when_some(task.summary.clone(), |d, summary| {
                d.child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(summary),
                )
            })
            .into_any_element()
    }

    /// The panel's view switch: Changes and Tasks.
    pub(super) fn right_tabs(
        &self,
        working: usize,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tab = |id: &'static str, label: String, view: RightView| {
            let active = self.right_view == view;
            div()
                .id(id)
                .test_support()
                .cursor_pointer()
                .px_2()
                .py_1()
                .rounded_md()
                .when(active, |d| {
                    d.font_weight(FontWeight::SEMIBOLD).bg(tokens.accent)
                })
                .when(!active, |d| d.text_color(tokens.muted_foreground))
                .on_click(cx.listener(move |this, _, _, cx| this.set_right_view(view, cx)))
                .child(label)
        };
        let tasks_label = if working > 0 {
            format!("Tasks · {working}")
        } else {
            "Tasks".to_owned()
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .child(tab("tab-changes", "Changes".to_owned(), RightView::Changes))
            .child(tab("tab-tasks", tasks_label, RightView::Tasks))
    }

    /// The thread header's Tasks button, with how many tasks are still going.
    pub(super) fn tasks_button(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tasks = self.state.tasks(thread);
        let working = tasks.iter().filter(|t| t.status.is_active()).count();
        if tasks.is_empty() && !self.tasks_view_open() {
            return None;
        }
        let active = self.tasks_view_open();
        Some(
            div()
                .id("toggle-tasks")
                .test_support()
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
                    gpui_kit::component::tooltip::Tooltip::new("Tasks and subagents")
                        .build(window, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| this.toggle_tasks(cx)))
                .child(Icon::new(IconName::Bot).small())
                .child(if working > 0 {
                    format!("{working} working")
                } else {
                    format!(
                        "{} task{}",
                        tasks.len(),
                        if tasks.len() == 1 { "" } else { "s" }
                    )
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

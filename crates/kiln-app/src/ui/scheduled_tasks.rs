//! The Scheduled tasks page, as T3's Settings → Scheduled tasks has it: each task's schedule,
//! next run and last result, with pause, edit, run now and delete, a link to the thread a
//! one-thread task posts to, and the "New task" form.

use chrono::Utc;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::backdrop::backdrop;
use crate::model::scheduled::status_line;
use crate::model::{
    Command, Environment, EnvironmentId, LastRun, ONCE_NOT_SUPPORTED, ProjectId, ScheduleKind,
    ScheduledTask, TaskAction, TaskDraft, ThreadMode, WorkspaceKind, scheduled,
};
use crate::theme::ActiveTokens as _;

/// The page's own state: the form when one is open, and the delete being confirmed.
#[derive(Default)]
pub(super) struct ScheduledUi {
    form: Option<TaskForm>,
    /// A delete asked for and not yet confirmed.
    confirming_delete: Option<(EnvironmentId, String)>,
    /// What the last row action said when it failed.
    notice: Option<String>,
}

/// What a row's controls are.
#[derive(Clone, Copy, PartialEq)]
enum RowState {
    Ready,
    /// Its delete is being confirmed.
    Deleting,
    /// This app may not change it.
    ReadOnly,
}

/// The form: the draft, and the fields the user types into.
struct TaskForm {
    draft: TaskDraft,
    title: Entity<InputState>,
    prompt: Entity<TextareaState>,
    interval: Entity<InputState>,
    time: Entity<InputState>,
    once: Entity<InputState>,
    base_ref: Entity<InputState>,
    checkout: Entity<InputState>,
    error: Option<String>,
    /// The save in flight, by its number: the form closes when the server answers it.
    saving: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

impl TaskForm {
    /// Copies what is typed into the draft.
    fn sync(&mut self, cx: &App) {
        let d = &mut self.draft;
        d.title = self.title.read(cx).value().to_string();
        d.prompt = self.prompt.read(cx).value().to_string();
        d.interval_minutes = self.interval.read(cx).value().to_string();
        d.time_of_day = self.time.read(cx).value().to_string();
        d.once_at = self.once.read(cx).value().to_string();
        d.base_ref = self.base_ref.read(cx).value().to_string();
        d.checkout_path = self.checkout.read(cx).value().to_string();
    }
}

/// A line that says why something is as it is, named for screen readers.
fn message(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    color: Hsla,
) -> impl IntoElement {
    let text = text.into();
    div()
        .id(id.into())
        .role(Role::Status)
        .aria_label(text.clone())
        .test_text(text.clone())
        .text_sm()
        .text_color(color)
        .child(text)
}

fn field(
    tokens: &crate::theme::Tokens,
    label: &'static str,
    hint: Option<&'static str>,
    body: impl IntoElement,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
        .child(body)
        .when_some(hint, |d, hint| {
            d.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(hint),
            )
        })
}

impl Workspace {
    /// Opens the page, with the New task form when `form` (the screenshot example:
    /// `--scheduled [form]`).
    pub fn scheduled_for_screenshot(
        &mut self,
        form: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_scheduled_tasks(window, cx);
        if form && let Some(environment) = self.state.new_task_target() {
            let mut draft = TaskDraft::new(environment, Utc::now());
            draft.title = "Morning triage".into();
            draft.prompt = "Summarise the issues opened overnight and flag anything urgent.".into();
            self.open_task_form(draft, window, cx);
        }
    }

    pub fn scheduled_open(&self) -> bool {
        self.scheduled.is_some()
    }

    /// Opens the page.
    pub fn open_scheduled_tasks(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.settings_open = false;
        self.scheduled = Some(ScheduledUi::default());
        cx.notify();
    }

    pub(super) fn close_scheduled_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scheduled.take().is_some() {
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Esc: the form first, then the page.
    pub(super) fn escape_scheduled_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &mut self.scheduled {
            Some(ui) if ui.form.is_some() => {
                ui.form = None;
                cx.notify();
            }
            Some(_) => self.close_scheduled_tasks(window, cx),
            None => {}
        }
    }

    /// The answer to a save or a row action.
    pub(super) fn finish_scheduled_action(
        &mut self,
        action: TaskAction,
        result: Result<(), String>,
    ) {
        let Some(ui) = &mut self.scheduled else {
            return;
        };
        match (action, result) {
            // The form that asked may be gone, and another open in its place.
            (TaskAction::Save(request), result) => {
                if let Some(form) = ui.form.as_mut().filter(|f| f.saving == Some(request)) {
                    match result {
                        Ok(()) => ui.form = None,
                        Err(message) => {
                            form.saving = None;
                            form.error = Some(message);
                        }
                    }
                }
            }
            (_, Ok(())) => ui.notice = None,
            (action, Err(message)) => {
                ui.notice = Some(format!("{}: {message}", action.failure_title()));
            }
        }
    }

    /// Opens the form. A draft without a project or model gets the environment's default as it
    /// is shown and saved, so what the environment reports later still counts.
    fn open_task_form(&mut self, draft: TaskDraft, window: &mut Window, cx: &mut Context<Self>) {
        let text =
            |window: &mut Window, cx: &mut Context<Self>, value: &str, hint: &'static str| {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
                let value = value.to_owned();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
                input
            };
        let title = text(window, cx, &draft.title, "e.g. Check for Sentry issues");
        let interval = text(window, cx, &draft.interval_minutes, "15");
        let time = text(window, cx, &draft.time_of_day, "09:00");
        let once = text(window, cx, &draft.once_at, "2026-01-31 15:00");
        let base_ref = text(window, cx, &draft.base_ref, "main");
        let checkout = text(window, cx, &draft.checkout_path, "/path/to/checkout");
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 8)
                .placeholder("What should the agent do each time this runs?")
        });
        let initial = draft.prompt.clone();
        prompt.update(cx, |prompt, cx| prompt.set_value(initial, window, cx));
        let mut subscriptions = Vec::new();
        for input in [&title, &interval, &time, &once, &base_ref, &checkout] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(
                        event,
                        InputEvent::PressEnter {
                            secondary: false,
                            ..
                        }
                    ) {
                        this.submit_task_form(window, cx);
                    }
                },
            ));
        }
        title.read(cx).focus_handle(cx).focus(window, cx);
        if let Some(ui) = &mut self.scheduled {
            ui.form = Some(TaskForm {
                draft,
                title,
                prompt,
                interval,
                time,
                once,
                base_ref,
                checkout,
                error: None,
                saving: None,
                _subscriptions: subscriptions,
            });
        }
        cx.notify();
    }

    fn new_task(
        &mut self,
        environment: EnvironmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_task_form(TaskDraft::new(environment, Utc::now()), window, cx);
    }

    fn edit_task(
        &mut self,
        environment: &EnvironmentId,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.state.scheduled_tasks().task(environment, id).cloned() else {
            return;
        };
        self.open_task_form(TaskDraft::edit(environment.clone(), &task), window, cx);
    }

    /// The "Runs on" pick: moves a new task to `environment`.
    fn set_task_environment(
        &mut self,
        environment: EnvironmentId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.task_save_blocker(&environment).is_some() {
            return;
        }
        let Some(form) = self.scheduled.as_mut().and_then(|ui| ui.form.as_mut()) else {
            return;
        };
        if form.saving.is_some() {
            return;
        }
        form.sync(cx);
        form.draft.move_to(environment);
        form.error = None;
        for (input, value) in [
            (&form.base_ref, &form.draft.base_ref),
            (&form.checkout, &form.draft.checkout_path),
        ] {
            input.update(cx, |input, cx| input.set_value(value.clone(), window, cx));
        }
        cx.notify();
    }

    pub(super) fn submit_task_form(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = self.scheduled.as_mut() else {
            return;
        };
        let Some(form) = ui.form.as_mut().filter(|form| form.saving.is_none()) else {
            return;
        };
        form.sync(cx);
        match self.state.task_input(&form.draft, Utc::now()) {
            Err(message) => form.error = Some(message),
            Ok(input) => {
                form.error = None;
                self.scheduled_saves += 1;
                form.saving = Some(self.scheduled_saves);
                let environment_id = form.draft.environment_id.clone();
                self.backend.execute(Command::SaveScheduledTask {
                    environment_id,
                    request: self.scheduled_saves,
                    input,
                });
            }
        }
        cx.notify();
    }

    fn act_on_task(
        &mut self,
        environment: &EnvironmentId,
        command: Command,
        cx: &mut Context<Self>,
    ) {
        // A menu or a delete being confirmed can outlive the permission it was opened with.
        if self.state.tasks_denied(environment).is_some() {
            return;
        }
        if let Some(ui) = &mut self.scheduled {
            ui.notice = None;
            ui.confirming_delete = None;
        }
        self.backend.execute(command);
        cx.notify();
    }

    // ---- rendering -----------------------------------------------------------------------

    pub(super) fn render_scheduled_tasks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let showing_form = self.scheduled.as_ref().is_some_and(|ui| ui.form.is_some());
        let body = if showing_form {
            self.render_task_form(window, cx).into_any_element()
        } else {
            self.render_task_list(cx).into_any_element()
        };
        let card = div()
            .id("scheduled-tasks")
            .test_support()
            .key_context("ScheduledTasks")
            .flex()
            .flex_col()
            .gap_4()
            .w(px(680.))
            .max_h(relative(0.88))
            .overflow_y_scroll()
            .p_5()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(body);
        backdrop(
            "scheduled-tasks-backdrop",
            px(56.),
            card,
            cx.listener(|this, _, window, cx| this.close_scheduled_tasks(window, cx)),
        )
    }

    fn render_task_list(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let now = Utc::now();
        let notice = self.scheduled.as_ref().and_then(|ui| ui.notice.clone());
        let confirming = self
            .scheduled
            .as_ref()
            .and_then(|ui| ui.confirming_delete.clone());
        let environments: Vec<_> = self
            .state
            .connected_environments()
            .into_iter()
            .map(|e| Environment {
                label: self.state.task_environment_label(e),
                ..e.clone()
            })
            .collect();
        let new_target = self.state.new_task_target();
        let many = environments.len() > 1;

        let mut sections = div().flex().flex_col().gap_4();
        let mut shown = 0;
        for environment in &environments {
            let Some(tasks) = self.state.scheduled_tasks().of(&environment.id).cloned() else {
                continue;
            };
            let mut rows = div().flex().flex_col().gap_2();
            let denied = self.state.tasks_denied(&environment.id);
            if let Some(reason) = denied {
                rows = rows.child(message(
                    SharedString::from(format!("scheduled-denied-{}", environment.id.as_str())),
                    reason,
                    tokens.muted_foreground,
                ));
            }
            if let Some(error) = &tasks.error
                && !tasks.loaded
            {
                rows = rows.child(
                    div()
                        .text_sm()
                        .text_color(tokens.error_foreground)
                        .child(format!("Could not load scheduled tasks: {error}")),
                );
            } else if !tasks.loaded {
                rows = rows.child(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child("Loading scheduled tasks…"),
                );
            } else if tasks.tasks.is_empty() {
                rows = rows.child(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child(format!("No tasks on {}", environment.label)),
                );
            }
            for task in &tasks.tasks {
                shown += 1;
                let deleting = confirming
                    .as_ref()
                    .is_some_and(|(e, id)| e == &environment.id && id == &task.id);
                rows = rows.child(self.render_task_row(
                    environment,
                    task,
                    tasks.time_zone.as_deref(),
                    match (denied, deleting) {
                        (Some(_), _) => RowState::ReadOnly,
                        (None, true) => RowState::Deleting,
                        (None, false) => RowState::Ready,
                    },
                    now,
                    cx,
                ));
            }
            sections = sections.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(many, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(tokens.muted_foreground)
                                .child(environment.label.to_uppercase()),
                        )
                    })
                    .child(rows),
            );
        }
        let _ = shown;

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Scheduled tasks"),
                            )
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                "Prompts an agent runs on a schedule, in a new thread or one you pick.",
                            )),
                    )
                    .child(
                        Button::new("scheduled-new")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label("New task")
                            .disabled(new_target.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(environment) = new_target.clone() {
                                    this.new_task(environment, window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("scheduled-close")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Close).small())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_scheduled_tasks(window, cx)
                            })),
                    ),
            )
            .when_some(notice, |d, notice| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .text_sm()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .child(notice),
                )
            })
            .when(environments.is_empty(), |d| {
                d.child(
                    div()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child("Connect to an environment to see its scheduled tasks."),
                )
            })
            .child(sections)
    }

    fn render_task_row(
        &self,
        machine: &Environment,
        task: &ScheduledTask,
        time_zone: Option<&str>,
        state: RowState,
        now: chrono::DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let environment = &machine.id;
        let deleting = state == RowState::Deleting;
        let read_only = state == RowState::ReadOnly;
        let named = format!("{} on {}", task.title, machine.label);
        let key = format!("{}-{}", environment.as_str(), task.id).replace(':', "-");
        let line = status_line(task, time_zone, now);
        let (badge, badge_color) = match task.last_run {
            LastRun::Never => (None, tokens.muted_foreground),
            LastRun::Running => (task.last_run.label(), tokens.warning),
            LastRun::Succeeded => (task.last_run.label(), tokens.success),
            LastRun::Failed => (task.last_run.label(), tokens.error),
        };
        let thread = task
            .thread_id
            .clone()
            .filter(|_| task.thread_mode != ThreadMode::NewThread)
            .map(|id| {
                let title = self
                    .state
                    .thread(&id)
                    .map(|t| t.title.trim().to_owned())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "Open thread".into());
                (id, title)
            });
        let (toggle_env, toggle_id, toggle_next) =
            (environment.clone(), task.id.clone(), !task.enabled);
        let (edit_env, edit_id) = (environment.clone(), task.id.clone());
        let (run_env, run_id) = (environment.clone(), task.id.clone());
        let (del_env, del_id) = (environment.clone(), task.id.clone());
        let webhook = task.is_webhook();
        let entity = cx.entity().downgrade();

        div()
            .id(SharedString::from(format!("scheduled-row-{key}")))
            .test_support()
            .flex()
            .items_start()
            .gap_3()
            .px_3()
            .py_2()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(task.title.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .max_h(px(32.))
                            .overflow_hidden()
                            .child(task.prompt.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(line)
                            .when_some(badge, |d, label| {
                                d.child(
                                    div()
                                        .px_1p5()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(badge_color)
                                        .text_color(badge_color)
                                        .child(label),
                                )
                            })
                            .when_some(thread, |d, (id, title)| {
                                d.child(
                                    div()
                                        .id(SharedString::from(format!("scheduled-thread-{key}")))
                                        .max_w(px(260.))
                                        .truncate()
                                        .underline()
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(tokens.foreground))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.close_scheduled_tasks(window, cx);
                                            this.select_thread(&id, window, cx);
                                        }))
                                        .child(title),
                                )
                            })
                            .when_some(task.last_run_error.clone(), |d, error| {
                                d.child(div().text_color(tokens.error_foreground).child(error))
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .when(deleting, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("scheduled-confirm-{key}")))
                                .danger()
                                .small()
                                .label("Delete")
                                .accessibility_label(format!("Delete {named}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act_on_task(
                                        &del_env,
                                        Command::DeleteScheduledTask {
                                            environment_id: del_env.clone(),
                                            id: del_id.clone(),
                                        },
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("scheduled-keep-{key}")))
                                .outline()
                                .small()
                                .label("Keep")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(ui) = &mut this.scheduled {
                                        ui.confirming_delete = None;
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!deleting, |d| {
                        d.child(
                            Switch::new(SharedString::from(format!("scheduled-enabled-{key}")))
                                .accessibility_label(format!("Enable {named}"))
                                .checked(task.enabled)
                                .disabled(read_only)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.act_on_task(
                                        &toggle_env,
                                        Command::SetScheduledTaskEnabled {
                                            environment_id: toggle_env.clone(),
                                            id: toggle_id.clone(),
                                            enabled: toggle_next,
                                        },
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("scheduled-menu-{key}")))
                                .ghost()
                                .small()
                                .icon(IconName::Ellipsis)
                                .accessibility_label(format!("Actions for {named}"))
                                .disabled(read_only)
                                .dropdown_menu(move |mut menu, _, _| {
                                    if !webhook {
                                        let (edit_entity, env, id) =
                                            (entity.clone(), edit_env.clone(), edit_id.clone());
                                        menu = menu.item(PopupMenuItem::new("Edit").on_click(
                                            move |_, window, cx| {
                                                let (env, id) = (env.clone(), id.clone());
                                                let _ = edit_entity.update(cx, |this, cx| {
                                                    this.edit_task(&env, &id, window, cx)
                                                });
                                            },
                                        ));
                                        let (run_entity, env, id) =
                                            (entity.clone(), run_env.clone(), run_id.clone());
                                        menu = menu.item(PopupMenuItem::new("Run now").on_click(
                                            move |_, _, cx| {
                                                let command = Command::RunScheduledTask {
                                                    environment_id: env.clone(),
                                                    id: id.clone(),
                                                };
                                                let _ = run_entity.update(cx, |this, cx| {
                                                    this.act_on_task(&env, command, cx)
                                                });
                                            },
                                        ));
                                    }
                                    let (del_entity, env, id) =
                                        (entity.clone(), edit_env.clone(), edit_id.clone());
                                    menu.item(PopupMenuItem::new("Delete").on_click(
                                        move |_, _, cx| {
                                            let target = (env.clone(), id.clone());
                                            let _ = del_entity.update(cx, |this, cx| {
                                                if let Some(ui) = &mut this.scheduled {
                                                    ui.confirming_delete = Some(target);
                                                }
                                                cx.notify();
                                            });
                                        },
                                    ))
                                }),
                        )
                    }),
            )
    }

    fn render_task_form(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let entity = cx.entity().downgrade();
        let Some(form) = self.scheduled.as_mut().and_then(|ui| ui.form.as_mut()) else {
            return div().into_any_element();
        };
        form.sync(cx);
        let draft = form.draft.clone();
        let editing = draft.editing.is_some();
        let environment = draft.environment_id.clone();
        let environment_label = self
            .state
            .environments()
            .iter()
            .find(|e| e.id == environment)
            .map_or_else(
                || "Unavailable environment".to_owned(),
                |e| self.state.task_environment_label(e),
            );
        let environments: Vec<(EnvironmentId, String, bool)> = self
            .state
            .connected_environments()
            .into_iter()
            .map(|e| {
                let label = self.state.task_environment_label(e);
                match self.state.tasks_denied(&e.id) {
                    None => (e.id.clone(), label, true),
                    Some(_) => {
                        let label = format!("{label} (no permission to schedule tasks)");
                        (e.id.clone(), label, false)
                    }
                }
            })
            .collect();
        let blocker = self.state.task_save_blocker(&environment);
        let support = self.state.task_support(&environment);
        let offers_once = self.state.offers_once(&draft);
        let projects: Vec<(ProjectId, String)> = self
            .state
            .task_projects(&environment)
            .into_iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        let project = self.state.task_project(&draft);
        let project_label = project
            .as_ref()
            .and_then(|id| {
                projects
                    .iter()
                    .find(|(p, _)| p == id)
                    .map(|(_, n)| n.clone())
            })
            .unwrap_or_else(|| "Select a project".into());
        let catalog = self
            .state
            .task_catalog(&environment)
            .cloned()
            .unwrap_or_default();
        let model = self.state.task_model(&draft);
        let model_label = model.as_ref().map_or_else(
            || "Select a model".to_owned(),
            |m| format!("{} · {}", catalog.provider_label(m), catalog.model_label(m)),
        );
        let groups = catalog.picker(model.as_ref());
        let form = self
            .scheduled
            .as_ref()
            .and_then(|ui| ui.form.as_ref())
            .expect("open");

        let choice = |id: &'static str, label: &str, picked: bool| {
            let button = Button::new(id).small().label(label.to_owned());
            if picked {
                button.primary()
            } else {
                button.outline()
            }
        };

        let busy = form.saving.is_some();
        let environment_menu = {
            let entity = entity.clone();
            let current = environment.clone();
            Button::new("task-environment")
                .outline()
                .small()
                .label(environment_label.clone())
                .accessibility_label(format!("Runs on {environment_label}"))
                .dropdown_caret(!editing)
                .disabled(editing || busy)
                .dropdown_menu(move |mut menu, _, _| {
                    for (id, label, permitted) in &environments {
                        let (entity, id) = (entity.clone(), id.clone());
                        menu = menu.item(
                            PopupMenuItem::new(label.clone())
                                .checked(id == current)
                                .disabled(!permitted)
                                .on_click(move |_, window, cx| {
                                    let id = id.clone();
                                    let _ = entity.update(cx, |this, cx| {
                                        this.set_task_environment(id, window, cx)
                                    });
                                }),
                        );
                    }
                    menu
                })
        };

        // Destination, project, model, workspace pickers are menus; the schedule kind and the
        // weekdays are segmented buttons.
        let project_menu = {
            let entity = entity.clone();
            Button::new("task-project")
                .outline()
                .small()
                .label(project_label)
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for (id, name) in &projects {
                        let (entity, id) = (entity.clone(), id.clone());
                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(
                            move |_, _, cx| {
                                let id = id.clone();
                                let _ = entity.update(cx, |this, cx| {
                                    if let Some(form) =
                                        this.scheduled.as_mut().and_then(|u| u.form.as_mut())
                                    {
                                        form.draft.project_id = Some(id);
                                    }
                                    cx.notify();
                                });
                            },
                        ));
                    }
                    menu
                })
        };
        let model_menu = {
            let entity = entity.clone();
            let catalog = catalog.clone();
            Button::new("task-model")
                .outline()
                .small()
                .icon(IconName::Bot)
                .label(model_label)
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for group in &groups {
                        let can_run = catalog
                            .instance(&group.instance_id)
                            .is_some_and(|i| i.can_run());
                        menu = menu.label(group.label.clone());
                        for model in &group.models {
                            let (instance_id, slug) =
                                (group.instance_id.clone(), model.slug.clone());
                            let (entity, catalog) = (entity.clone(), catalog.clone());
                            menu = menu.item(
                                PopupMenuItem::new(model.name.clone())
                                    .checked(model.selected)
                                    .disabled(!can_run)
                                    .on_click(move |_, _, cx| {
                                        let selection = catalog.select_model(&instance_id, &slug);
                                        let _ = entity.update(cx, |this, cx| {
                                            if let Some(form) = this
                                                .scheduled
                                                .as_mut()
                                                .and_then(|u| u.form.as_mut())
                                            {
                                                form.draft.model = selection;
                                            }
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                    }
                    menu
                })
        };
        let destination_menu = {
            let entity = entity.clone();
            Button::new("task-destination")
                .outline()
                .small()
                .label(draft.thread_mode.label())
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for mode in ThreadMode::ALL {
                        let entity = entity.clone();
                        menu = menu.item(PopupMenuItem::new(mode.label()).on_click(
                            move |_, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if let Some(form) =
                                        this.scheduled.as_mut().and_then(|u| u.form.as_mut())
                                    {
                                        form.draft.thread_mode = mode;
                                    }
                                    cx.notify();
                                });
                            },
                        ));
                    }
                    menu
                })
        };
        let workspace_menu = {
            let entity = entity.clone();
            Button::new("task-workspace")
                .outline()
                .small()
                .label(draft.workspace.label())
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for kind in [
                        WorkspaceKind::Root,
                        WorkspaceKind::Worktree,
                        WorkspaceKind::Existing,
                    ] {
                        let entity = entity.clone();
                        menu = menu.item(PopupMenuItem::new(kind.label()).on_click(
                            move |_, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    if let Some(form) =
                                        this.scheduled.as_mut().and_then(|u| u.form.as_mut())
                                    {
                                        form.draft.workspace = kind;
                                    }
                                    cx.notify();
                                });
                            },
                        ));
                    }
                    menu
                })
        };

        let schedule_kind = div().flex().gap_1().children(
            ScheduleKind::ALL
                .into_iter()
                .filter(|kind| {
                    // The kind chosen stays in sight on a server that cannot save it.
                    *kind != ScheduleKind::Once || offers_once || draft.kind == ScheduleKind::Once
                })
                .map(|kind| {
                    let id = match kind {
                        ScheduleKind::Fixed => "task-kind-fixed",
                        ScheduleKind::Interval => "task-kind-interval",
                        ScheduleKind::Once => "task-kind-once",
                    };
                    choice(id, kind.label(), draft.kind == kind).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Some(form) =
                                this.scheduled.as_mut().and_then(|u| u.form.as_mut())
                            {
                                form.draft.kind = kind;
                            }
                            cx.notify();
                        },
                    ))
                }),
        );
        let weekdays = div().flex().gap_1().children((0..7usize).map(|day| {
            let button = Button::new(SharedString::from(format!("task-day-{day}")))
                .small()
                .label(&scheduled::weekday_short(day as u8)[..2]);
            let button = if draft.weekdays[day] {
                button.primary()
            } else {
                button.outline()
            };
            button.on_click(cx.listener(move |this, _, _, cx| {
                if let Some(form) = this.scheduled.as_mut().and_then(|u| u.form.as_mut()) {
                    form.draft.toggle_weekday(day);
                }
                cx.notify();
            }))
        }));

        let schedule_fields = match draft.kind {
            ScheduleKind::Fixed => div()
                .flex()
                .flex_col()
                .gap_2()
                .child(field(
                    &tokens,
                    "Time",
                    Some("24-hour, in the server's time zone."),
                    Input::new(&form.time).aria_label("Time"),
                ))
                .child(field(&tokens, "Days to run", None, weekdays)),
            ScheduleKind::Interval => div().child(field(
                &tokens,
                "Every",
                Some("minutes, at least 1"),
                Input::new(&form.interval).aria_label("Every, in minutes"),
            )),
            ScheduleKind::Once => div().child(field(
                &tokens,
                "Run at",
                Some("Your local date and time, like 2026-01-31 15:00."),
                Input::new(&form.once).aria_label("Run at"),
            )),
        };

        let error = form.error.clone();
        let once_refused = draft.kind == ScheduleKind::Once && !offers_once;
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if editing { "Edit task" } else { "New task" }),
            )
            .when_some(blocker, |d, blocker| {
                d.child(message("task-blocker", blocker, tokens.error_foreground))
            })
            .child(field(
                &tokens,
                "Runs on",
                None,
                div().flex().child(environment_menu),
            ))
            .child(field(
                &tokens,
                "Name",
                None,
                Input::new(&form.title).aria_label("Name"),
            ))
            .child(field(
                &tokens,
                "Project",
                None,
                div().flex().child(project_menu),
            ))
            .child(field(
                &tokens,
                "Workspace",
                None,
                div().flex().child(workspace_menu),
            ))
            .when(draft.workspace == WorkspaceKind::Worktree, |d| {
                d.child(field(
                    &tokens,
                    "Base branch",
                    None,
                    Input::new(&form.base_ref).aria_label("Base branch"),
                ))
            })
            .when(draft.workspace == WorkspaceKind::Existing, |d| {
                d.child(field(
                    &tokens,
                    "Checkout path",
                    None,
                    Input::new(&form.checkout).aria_label("Checkout path"),
                ))
            })
            .child(field(
                &tokens,
                "Prompt",
                None,
                Textarea::new(&form.prompt).aria_label("Prompt"),
            ))
            .child(field(
                &tokens,
                "Model",
                None,
                div().flex().child(model_menu),
            ))
            .child(field(
                &tokens,
                "Destination",
                Some(draft.thread_mode.hint()),
                div()
                    .flex()
                    .map(|d| match (support.thread_modes, draft.thread_mode) {
                        (true, _) => d.child(destination_menu),
                        (false, mode) => d.text_sm().child(mode.label()),
                    }),
            ))
            .child(field(&tokens, "Schedule", None, schedule_kind))
            .child(schedule_fields)
            .when(once_refused, |d| {
                d.child(message(
                    "task-once-refused",
                    ONCE_NOT_SUPPORTED,
                    tokens.error_foreground,
                ))
            })
            .when_some(error, |d, error| {
                d.child(
                    div()
                        .p_2()
                        .rounded_md()
                        .bg(tokens.error_surface)
                        .child(message("task-error", error, tokens.error_foreground)),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("task-cancel")
                            .outline()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ui) = &mut this.scheduled {
                                    ui.form = None;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("task-save")
                            .primary()
                            .small()
                            .label(if busy {
                                "Saving…"
                            } else if editing {
                                "Save task"
                            } else {
                                "Create task"
                            })
                            .disabled(busy || blocker.is_some())
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.submit_task_form(window, cx)
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// The Settings entry that opens the page.
    pub(super) fn render_scheduled_section(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let count = self.state.scheduled_tasks().total();
        div()
            .id("settings-scheduled-tasks")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child("SCHEDULED TASKS"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().child("Run prompts on a schedule"))
                            .child(div().text_xs().text_color(tokens.muted_foreground).child(
                                if count == 0 {
                                    "Nothing is scheduled.".to_owned()
                                } else {
                                    format!("{count} scheduled")
                                },
                            )),
                    )
                    .child(
                        Button::new("settings-open-scheduled")
                            .outline()
                            .small()
                            .label("Manage…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_scheduled_tasks(window, cx)
                            })),
                    ),
            )
    }
}

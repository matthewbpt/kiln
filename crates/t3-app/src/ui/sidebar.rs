//! Left sidebar: environment headers → collapsible projects → thread rows.

use chrono::{DateTime, Utc};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::manage::{ThreadMenu, project_menu, thread_menu};
use super::{NewThread, NewThreadInCurrentProject, Workspace};
use crate::model::{ConnectionState, EnvironmentId, EnvironmentKind, ThreadShell, ThreadStatus};
use crate::theme::{ActiveTokens as _, Tokens};

/// Height reserved for the macOS traffic lights / titlebar drag area.
pub(crate) const TITLEBAR_HEIGHT: f32 = 52.;

impl Workspace {
    pub(super) fn render_sidebar(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        let selected = self.state.selected().cloned();
        let mut list = div()
            .id("sidebar-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2();

        for env in self.state.sidebar() {
            let env_kind = match env.environment.kind {
                EnvironmentKind::Local => "Local",
                EnvironmentKind::Remote => "Remote",
            };
            let connection = match env.environment.connection {
                ConnectionState::Connected => tokens.success,
                ConnectionState::Connecting | ConnectionState::Backoff => tokens.warning,
                ConnectionState::AuthFailed => tokens.error,
                ConnectionState::Disconnected => tokens.muted_foreground,
            };
            let remove_id = env.environment.id.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!(
                        "env-{}",
                        env.environment.id.as_str()
                    )))
                    .group("env-header")
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .pt_4()
                    .pb_1()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .child(
                        Icon::new(match env.environment.kind {
                            EnvironmentKind::Local => IconName::HardDrive,
                            EnvironmentKind::Remote => IconName::Globe,
                        })
                        .xsmall(),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(env.environment.label.clone()),
                    )
                    .child(div().size(px(6.)).rounded_full().bg(connection))
                    .when(
                        env.environment.connection != ConnectionState::Connected,
                        |d| {
                            d.child(
                                div()
                                    .text_color(connection)
                                    .child(env.environment.connection.label()),
                            )
                        },
                    )
                    .child(div().flex_1())
                    .when(env.environment.kind == EnvironmentKind::Remote, |d| {
                        d.child(
                            div()
                                .id(SharedString::from(format!(
                                    "remove-env-{}",
                                    env.environment.id.as_str()
                                )))
                                .invisible()
                                .group_hover("env-header", |s| s.visible())
                                .p_0p5()
                                .rounded_sm()
                                .cursor_pointer()
                                .hover(|s| s.bg(tokens.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_environment(&remove_id, cx)
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        )
                    })
                    .when(env.environment.kind == EnvironmentKind::Remote, |d| {
                        d.child(env_kind)
                    }),
            );

            let env_id = env.environment.id.clone();
            let no_projects = env.projects.is_empty();
            if env.archived_projects > 0 {
                list = list.child(
                    div()
                        .px_2()
                        .pb_1()
                        .text_xs()
                        .text_color(tokens.sidebar_muted_foreground)
                        .child(format!(
                            "{} archived — use Show archived below",
                            env.archived_projects
                        )),
                );
            }
            for project in env.projects {
                let pid = project.project.id.clone();
                let pid_new = pid.clone();
                let menu_info = self.project_menu_info(&pid);
                let entity = cx.entity();
                let row = div()
                    .id(SharedString::from(format!("project-{}", pid.as_str())))
                    .test_support()
                    .group("project-row")
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .h(px(30.))
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(tokens.sidebar_foreground)
                    .when(project.project.archived, |d| d.opacity(0.6))
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.toggle_project_collapsed(&pid);
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if project.collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .xsmall()
                        .text_color(tokens.sidebar_muted_foreground),
                    )
                    .child(
                        Icon::new(if project.collapsed {
                            IconName::FolderClosed
                        } else {
                            IconName::FolderOpen
                        })
                        .small()
                        .text_color(tokens.sidebar_muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(project.project.name.clone()),
                    )
                    .when_some(menu_info.clone(), |d, info| {
                        d.child(
                            div()
                                .id(SharedString::from(format!(
                                    "project-menu-{}",
                                    info.id.as_str()
                                )))
                                .test_support()
                                .invisible()
                                .group_hover("project-row", |s| s.visible())
                                .on_click(|_, _, cx| cx.stop_propagation())
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "project-menu-button-{}",
                                        info.id.as_str()
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Ellipsis)
                                    .tooltip("Project actions")
                                    .dropdown_menu(project_menu(entity.clone(), info)),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "new-thread-{}",
                                pid_new.as_str()
                            )))
                            .invisible()
                            .group_hover("project-row", |s| s.visible())
                            .p_0p5()
                            .rounded_sm()
                            .hover(|s| s.bg(tokens.accent))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.new_thread_in(&pid_new, window, cx);
                            }))
                            .child(
                                Icon::new(IconName::Plus)
                                    .xsmall()
                                    .text_color(tokens.sidebar_muted_foreground),
                            ),
                    );
                match menu_info {
                    Some(info) => list = list.child(row.context_menu(project_menu(entity, info))),
                    None => list = list.child(row),
                }

                for thread in &project.threads {
                    let status = self
                        .state
                        .thread_status(&thread.id)
                        .unwrap_or(ThreadStatus::Idle);
                    let is_selected = selected.as_ref() == Some(&thread.id);
                    let menu = self.thread_menu_info(&thread.id);
                    list = list.child(thread_row(thread, status, is_selected, menu, &tokens, cx));
                }
                if !project.collapsed && project.threads.is_empty() {
                    list = list.child(
                        div()
                            .pl(px(30.))
                            .py_1()
                            .text_xs()
                            .text_color(tokens.sidebar_muted_foreground)
                            .child("No threads yet"),
                    );
                }
            }
            list = list.child(add_project_entry(&env_id, no_projects, &tokens, cx));
        }

        if self.state.environments().is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .pt_6()
                    .text_sm()
                    .text_color(tokens.sidebar_muted_foreground)
                    .child("No environments yet. Add one to see its projects and threads."),
            );
        }

        let archived_total: usize = self
            .state
            .sidebar()
            .iter()
            .map(|e| {
                e.archived_projects + e.projects.iter().map(|p| p.archived_count).sum::<usize>()
            })
            .sum();
        let show_archived = self.state.show_archived();

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(self.sidebar_width)
            .h_full()
            .bg(tokens.sidebar)
            .border_r_1()
            .border_color(tokens.border)
            .child(
                // Titlebar strip: drag area + app name + new thread.
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(TITLEBAR_HEIGHT))
                    .pl(px(if cfg!(target_os = "macos") { 84. } else { 14. }))
                    .pr_2()
                    .window_control_area(WindowControlArea::Drag)
                    .child(
                        div()
                            .flex_1()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_sm()
                            .child("t3r"),
                    )
                    .child(
                        div()
                            .id("new-thread")
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .text_xs()
                            .text_color(tokens.sidebar_muted_foreground)
                            .hover(|s| s.bg(tokens.sidebar_row_hover).text_color(tokens.foreground))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                                // Shift-click skips the project chooser.
                                if event.modifiers().shift {
                                    this.new_thread_in_current_project(
                                        &NewThreadInCurrentProject,
                                        window,
                                        cx,
                                    )
                                } else {
                                    this.new_thread(&NewThread, window, cx)
                                }
                            }))
                            .child(Icon::new(IconName::Plus).xsmall())
                            .child("New thread"),
                    ),
            )
            .child(list)
            .when_some(self.info.clone(), |d, info| {
                d.child(
                    div()
                        .id("sidebar-info")
                        .test_support()
                        .flex_none()
                        .mx_2()
                        .mb_1()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .bg(tokens.accent)
                        .text_color(tokens.foreground)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.info = None;
                            cx.notify();
                        }))
                        .child(info),
                )
            })
            .when_some(self.notice.clone(), |d, notice| {
                d.child(
                    div()
                        .id("sidebar-notice")
                        .test_support()
                        .flex_none()
                        .mx_2()
                        .mb_1()
                        .p_2()
                        .rounded_md()
                        .text_xs()
                        .cursor_pointer()
                        .bg(tokens.error_surface)
                        .text_color(tokens.error_foreground)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.notice = None;
                            cx.notify();
                        }))
                        .child(notice),
                )
            })
            .child(
                div()
                    .id("add-environment-button")
                    .test_support()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .mx_2()
                    .px_2()
                    .h(px(30.))
                    .rounded_md()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_add_environment(window, cx)),
                    )
                    .child(Icon::new(IconName::Globe).xsmall())
                    .child("Add environment"),
            )
            .child(
                div()
                    .id("open-settings")
                    .test_support()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .mx_2()
                    .px_2()
                    .h(px(30.))
                    .rounded_md()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx)))
                    .child(Icon::new(IconName::Settings).xsmall())
                    .child("Settings"),
            )
            .child(
                div()
                    .id("toggle-archived")
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .mx_2()
                    .mb_2()
                    .px_2()
                    .h(px(30.))
                    .rounded_md()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.toggle_show_archived();
                        cx.notify();
                    }))
                    .child(Icon::new(IconName::Inbox).xsmall())
                    .child(if show_archived {
                        "Hide archived".to_string()
                    } else if archived_total > 0 {
                        format!("Show archived ({archived_total})")
                    } else {
                        "Show archived".to_string()
                    }),
            )
    }
}

/// The way to add a project on one environment: a quiet row under its projects, or, when it
/// has none, an explanation with a button.
fn add_project_entry(
    environment_id: &EnvironmentId,
    empty: bool,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let id = environment_id.clone();
    let open =
        cx.listener(move |this, _, window, cx| this.open_add_project(Some(id.clone()), window, cx));
    let button = div()
        .id(SharedString::from(format!(
            "add-project-{}",
            environment_id.as_str()
        )))
        .test_support()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .h(px(28.))
        .rounded_md()
        .text_xs()
        .text_color(tokens.sidebar_muted_foreground)
        .cursor_pointer()
        .hover(|s| {
            s.bg(tokens.sidebar_row_hover)
                .text_color(tokens.sidebar_foreground)
        })
        .on_click(open)
        .child(Icon::new(IconName::Plus).xsmall())
        .child("Add project");
    if empty {
        div()
            .id(SharedString::from(format!(
                "no-projects-{}",
                environment_id.as_str()
            )))
            .test_support()
            .flex()
            .flex_col()
            .items_start()
            .gap_1()
            .px_2()
            .py_2()
            .child(
                div()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .child("No projects yet. Add a folder to start your first thread."),
            )
            .child(button.border_1().border_color(tokens.border).px_2p5())
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(format!(
                "add-project-row-{}",
                environment_id.as_str()
            )))
            .flex()
            .flex_col()
            .child(button)
            .into_any_element()
    }
}

fn thread_row(
    thread: &ThreadShell,
    status: ThreadStatus,
    selected: bool,
    menu: Option<ThreadMenu>,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let id = thread.id.clone();
    let dot = tokens.status_color(status);
    let entity = cx.entity();
    let row = div()
        .id(SharedString::from(format!("thread-{}", thread.id.as_str())))
        .test_support()
        .group("thread-row")
        .flex()
        .items_center()
        .gap_2()
        .h(px(30.))
        .pl(px(30.))
        .pr_2()
        .rounded_md()
        .cursor_pointer()
        .text_sm()
        .when(selected, |d| {
            d.bg(tokens.sidebar_row_selected)
                .shadow_xs()
                .text_color(tokens.foreground)
        })
        .when(!selected, |d| {
            d.text_color(tokens.sidebar_foreground.opacity(0.85))
                .hover(|s| s.bg(tokens.sidebar_row_hover))
        })
        .when(thread.archived, |d| d.opacity(0.6))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.select_thread(&id, window, cx);
            this.focus.focus(window, cx);
        }))
        .child(
            div()
                .flex_none()
                .size(px(7.))
                .rounded_full()
                .when_some(dot, |d, c| d.bg(c)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(thread.title.clone()),
        )
        .child(
            // The age gives way to the actions button while the row is hovered.
            div()
                .relative()
                .flex_none()
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.sidebar_muted_foreground)
                        .group_hover("thread-row", |s| s.invisible())
                        .child(relative_time(thread.updated_at, Utc::now())),
                )
                .when_some(menu.clone(), |d, info| {
                    d.child(
                        div()
                            .id(SharedString::from(format!(
                                "thread-menu-{}",
                                info.id.as_str()
                            )))
                            .test_support()
                            .absolute()
                            .top(px(-6.))
                            .right(px(-4.))
                            .invisible()
                            .group_hover("thread-row", |s| s.visible())
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                Button::new(SharedString::from(format!(
                                    "thread-menu-button-{}",
                                    info.id.as_str()
                                )))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Ellipsis)
                                .tooltip("Thread actions")
                                .dropdown_menu(thread_menu(entity.clone(), info)),
                            ),
                    )
                }),
        );
    match menu {
        Some(info) => row
            .context_menu(thread_menu(entity, info))
            .into_any_element(),
        None => row.into_any_element(),
    }
}

/// Compact relative timestamp like T3's sidebar ("now", "5m", "3h", "2d").
pub(crate) fn relative_time(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - at).num_seconds().max(0);
    match secs {
        0..60 => "now".into(),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: the gpui glob would shadow `#[test]`.
    use super::{Utc, relative_time};

    #[test]
    fn relative_time_buckets() {
        let now = Utc::now();
        let ago = |s| relative_time(now - chrono::Duration::seconds(s), now);
        assert_eq!(ago(5), "now");
        assert_eq!(ago(300), "5m");
        assert_eq!(ago(3 * 3600), "3h");
        assert_eq!(ago(2 * 86_400 + 5), "2d");
    }
}

//! Left sidebar: the thread list in one of three layouts (merged, by machine, by project), with
//! the pinned threads above it and the Working, Snoozed and Settled shelves under it. What goes
//! where is [`crate::model::sidebar`].

use std::rc::Rc;

use chrono::{DateTime, Utc};
use gpui_kit::assets::IconName as Glyph;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::manage::{ProjectMenu, ThreadMenu, project_group_menu, thread_menu};
use super::window_frame::claim_press;
use super::{NewThread, NewThreadInCurrentProject, Workspace};
use crate::model::{
    ConnectionState, EnvironmentId, EnvironmentKind, GroupKey, RowTriage, SidebarGroup,
    SidebarListMode, SidebarRow, SidebarShelf, ThreadId, snooze,
};
use crate::theme::{ActiveTokens as _, Tokens};

/// Height reserved for the macOS traffic lights / titlebar drag area.
pub(crate) const TITLEBAR_HEIGHT: f32 = 52.;

impl Workspace {
    pub fn set_list_mode(&mut self, mode: SidebarListMode, cx: &mut Context<Self>) {
        self.state.set_list_mode(mode);
        self.save_preferences(cx);
        cx.notify();
    }

    /// Opens the Working, Snoozed and Settled shelves (they start closed).
    pub fn open_shelves(&mut self, cx: &mut Context<Self>) {
        if !self.state.working_expanded() {
            self.state.toggle_working_expanded();
        }
        if !self.state.snoozed_expanded() {
            self.state.toggle_snoozed_expanded();
        }
        if !self.state.settled_expanded() {
            self.state.toggle_settled_expanded();
        }
        cx.notify();
    }

    pub(super) fn render_sidebar(&mut self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        // Inside a task, the row lit is the thread that started it.
        let selected = self
            .state
            .selected()
            .map(|id| self.state.listed_ancestor(id));
        let now = Utc::now();
        self.state.tick(now);
        let sidebar = self.state.sidebar_list_at(now);
        let mode = sidebar.mode;
        let empty_workspace = self.state.active_workspace().is_some()
            && sidebar.archived_hidden == 0
            && sidebar.groups.iter().all(|group| group.projects.is_empty());
        let mut list = div()
            .id("sidebar-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2()
            .children(self.render_server_problem(&tokens));

        // The machine headers carry the connection state; the other layouts only say so when a
        // machine is not reachable.
        if mode != SidebarListMode::ByMachine {
            for env in self
                .state
                .environments()
                .iter()
                .filter(|e| e.connection != ConnectionState::Connected)
            {
                list = list.child(
                    div()
                        .id(SharedString::from(format!(
                            "env-notice-{}",
                            env.id.as_str()
                        )))
                        .px_2()
                        .pt_2()
                        .text_xs()
                        .text_color(tokens.sidebar_muted_foreground)
                        .child(format!("{} · {}", env.label, env.connection.label())),
                );
            }
        }

        if !sidebar.pinned.is_empty() {
            list = list.child(
                div()
                    .id("pinned-header")
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tokens.sidebar_muted_foreground)
                    .child(Icon::new(IconName::Star).xsmall())
                    .child("Pinned"),
            );
            for row in &sidebar.pinned {
                list = list.child(self.thread_row(row, selected.as_ref(), false, now, &tokens, cx));
            }
        }

        for group in &sidebar.groups {
            match &group.key {
                GroupKey::All => {}
                GroupKey::Machine(_) => list = list.child(machine_header(group, &tokens, cx)),
                GroupKey::Project(_) => {
                    list = list.child(self.project_group_header(group, &tokens, cx))
                }
            }
            let indent = group.key != GroupKey::All;
            for row in &group.rows {
                list =
                    list.child(self.thread_row(row, selected.as_ref(), indent, now, &tokens, cx));
            }
            if indent && !group.collapsed && group.rows.is_empty() {
                let line = div()
                    .pl(px(30.))
                    .py_1()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .child("No threads yet");
                match &group.key {
                    GroupKey::Machine(env_id) if self.state.projects_loaded(env_id) => {
                        let id = format!("no-threads-{}", env_id.as_str());
                        list = list.child(line.id(SharedString::from(id)).test_support());
                    }
                    GroupKey::Machine(_) => {}
                    _ => list = list.child(line),
                }
            }
            if let (GroupKey::Machine(env_id), false) = (&group.key, group.collapsed) {
                if group.archived_projects > 0 {
                    list = list.child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_xs()
                            .text_color(tokens.sidebar_muted_foreground)
                            .child(format!(
                                "{} archived — use Show archived below",
                                group.archived_projects
                            )),
                    );
                }
                if self.state.projects_loaded(env_id) {
                    list = list.child(add_project_entry(
                        Some(env_id),
                        group.projects.is_empty(),
                        &tokens,
                        cx,
                    ));
                }
            }
        }
        if mode != SidebarListMode::ByMachine {
            // A machine with no project at all says how to add one; otherwise one quiet row.
            for env in self.state.environments() {
                if self.state.projects_loaded(&env.id) && !self.state.has_projects_on(&env.id) {
                    list = list.child(add_project_entry(Some(&env.id), true, &tokens, cx));
                }
            }
            if self.state.has_projects() {
                list = list.child(add_project_entry(None, false, &tokens, cx));
            }
            if mode == SidebarListMode::Merged
                && self.state.has_projects()
                && sidebar.groups[0].rows.is_empty()
                && sidebar.working.count + sidebar.settled.count == 0
            {
                list = list.child(
                    div()
                        .id("no-threads")
                        .px_2()
                        .pt_2()
                        .text_xs()
                        .text_color(tokens.sidebar_muted_foreground)
                        .child("No threads yet. Start one with New thread."),
                );
            }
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

        let archived_total = sidebar.archived_hidden;
        let show_archived = self.state.show_archived();
        // Working and Settled sit under the list, whatever the layout, so what is running (and
        // what was put away) is always one click away.
        let shelves = div()
            .flex()
            .flex_col()
            .flex_none()
            .px_2()
            .child(self.shelf(
                "working",
                "Working",
                &sidebar.working,
                selected.as_ref(),
                now,
                &tokens,
                cx,
            ))
            .child(self.shelf(
                "snoozed",
                "Snoozed",
                &sidebar.snoozed,
                selected.as_ref(),
                now,
                &tokens,
                cx,
            ))
            .child(self.shelf(
                "settled",
                "Settled",
                &sidebar.settled,
                selected.as_ref(),
                now,
                &tokens,
                cx,
            ));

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
                    .map(|strip| self.title_strip(strip, cx))
                    .child(
                        img(crate::icon::SIDEBAR_ICON)
                            .flex_none()
                            .size(px(16.))
                            .mr(px(6.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_sm()
                            .child("Kiln"),
                    )
                    .child(claim_press(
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
                    )),
            )
            .child(self.render_workspace_switcher(cx))
            .when_else(
                empty_workspace,
                |d| {
                    d.child(
                        div()
                            .id("empty-workspace")
                            .test_support()
                            .flex_1()
                            .px_4()
                            .py_3()
                            .text_sm()
                            .text_color(tokens.sidebar_muted_foreground)
                            .child("This workspace has no projects.")
                            .child(
                                div()
                                    .mt_1()
                                    .mb_2()
                                    .text_xs()
                                    .child("Move projects here from All projects."),
                            )
                            .child(add_project_entry(None, false, &tokens, cx)),
                    )
                },
                |d| d.child(list).child(shelves),
            )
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
                    .role(Role::Button)
                    .aria_label("Settings")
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

/// The way to add a project: a quiet row under the projects, or, when `empty`, an explanation
/// with a button. `environment` is the machine it adds to (else the first reachable one).
fn add_project_entry(
    environment: Option<&EnvironmentId>,
    empty: bool,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let suffix = environment.map_or(String::new(), |e| format!("-{}", e.as_str()));
    let target = environment.cloned();
    let open =
        cx.listener(move |this, _, window, cx| this.open_add_project(target.clone(), window, cx));
    let button = div()
        .id(SharedString::from(format!("add-project{suffix}")))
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
            .id(SharedString::from(format!("no-projects{suffix}")))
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
                    .child(match environment {
                        Some(_) => "No projects yet. Add a folder to start your first thread.",
                        None => "No projects yet.",
                    }),
            )
            .child(button.border_1().border_color(tokens.border).px_2p5())
            .into_any_element()
    } else {
        div()
            .id(SharedString::from(format!("add-project-row{suffix}")))
            .flex()
            .flex_col()
            .child(button)
            .into_any_element()
    }
}

/// A machine's header in the by-machine list: connection state, a count, and a chevron that
/// folds its threads away.
fn machine_header(
    group: &SidebarGroup<'_>,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let Some(environment) = group.environment else {
        return div().into_any_element();
    };
    let key = group.key.clone();
    let connection = match environment.connection {
        ConnectionState::Connected => tokens.success,
        ConnectionState::Connecting | ConnectionState::Backoff => tokens.warning,
        ConnectionState::AuthFailed => tokens.error,
        ConnectionState::Disconnected => tokens.muted_foreground,
    };
    let remote = environment.kind == EnvironmentKind::Remote;
    let remove_id = environment.id.clone();
    div()
        .id(SharedString::from(format!(
            "env-{}",
            environment.id.as_str()
        )))
        .test_support()
        .group("env-header")
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .pt_4()
        .pb_1()
        .text_xs()
        .cursor_pointer()
        .text_color(tokens.sidebar_muted_foreground)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.state.toggle_group_collapsed(&key);
            cx.notify();
        }))
        .child(
            Icon::new(if group.collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .xsmall(),
        )
        .child(
            Icon::new(match environment.kind {
                EnvironmentKind::Local => IconName::HardDrive,
                EnvironmentKind::Remote => IconName::Globe,
            })
            .xsmall(),
        )
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(environment.label.clone()),
        )
        .child(div().size(px(6.)).rounded_full().bg(connection))
        .when(environment.connection != ConnectionState::Connected, |d| {
            d.child(
                div()
                    .text_color(connection)
                    .child(environment.connection.label()),
            )
        })
        .when(group.collapsed && group.thread_count > 0, |d| {
            d.child(format!("{}", group.thread_count))
        })
        .child(div().flex_1())
        .when(remote, |d| {
            d.child(
                div()
                    .id(SharedString::from(format!(
                        "remove-env-{}",
                        environment.id.as_str()
                    )))
                    .invisible()
                    .group_hover("env-header", |s| s.visible())
                    .p_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.remove_environment(&remove_id, cx)
                    }))
                    .child(Icon::new(IconName::Close).xsmall()),
            )
            .child("Remote")
        })
        .into_any_element()
}

impl Workspace {
    /// A project's header in the by-project list. The group may stand for the same repository on
    /// several machines; its menu then has each machine's copy in turn.
    fn project_group_header(
        &self,
        group: &SidebarGroup<'_>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = group.key.clone();
        let new_in = group.projects.first().map(|p| p.id.clone());
        let members: Vec<(String, ProjectMenu)> = group
            .projects
            .iter()
            .filter_map(|p| {
                let machine = self
                    .state
                    .environments()
                    .iter()
                    .find(|e| e.id == p.environment_id)
                    .map_or_else(String::new, |e| e.label.clone());
                Some((machine, self.project_menu_info(&p.id)?))
            })
            .collect();
        let entity = cx.entity();
        let anchor = group.projects.first().map(|p| p.id.as_str()).unwrap_or("");
        let row = div()
            .id(SharedString::from(format!("project-{anchor}")))
            .test_support()
            .group("project-row")
            .flex()
            .items_center()
            .gap_1p5()
            .h(px(30.))
            .mt_2()
            .px_2()
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .text_color(tokens.sidebar_foreground)
            .hover(|s| s.bg(tokens.sidebar_row_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state.toggle_group_collapsed(&key);
                cx.notify();
            }))
            .child(
                Icon::new(if group.collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .xsmall()
                .text_color(tokens.sidebar_muted_foreground),
            )
            .child(
                Icon::new(if group.collapsed {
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
                    .child(group.label.clone()),
            )
            .when(group.pinned, |d| {
                d.child(
                    Icon::new(IconName::Star)
                        .xsmall()
                        .text_color(tokens.sidebar_muted_foreground),
                )
            })
            .when(group.collapsed && group.thread_count > 0, |d| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.sidebar_muted_foreground)
                        .child(format!("{}", group.thread_count)),
                )
            })
            .when(!members.is_empty(), |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!("project-menu-{anchor}")))
                        .test_support()
                        .invisible()
                        .group_hover("project-row", |s| s.visible())
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            Button::new(SharedString::from(format!(
                                "project-menu-button-{anchor}"
                            )))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Ellipsis)
                            .tooltip("Project actions")
                            .dropdown_menu(project_group_menu(entity.clone(), members.clone())),
                        ),
                )
            })
            .when_some(new_in, |d, project| {
                d.child(
                    div()
                        .id(SharedString::from(format!(
                            "new-thread-{}",
                            project.as_str()
                        )))
                        .invisible()
                        .group_hover("project-row", |s| s.visible())
                        .p_0p5()
                        .rounded_sm()
                        .hover(|s| s.bg(tokens.accent))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.new_thread_in(&project, window, cx);
                        }))
                        .child(
                            Icon::new(IconName::Plus)
                                .xsmall()
                                .text_color(tokens.sidebar_muted_foreground),
                        ),
                )
            });
        if members.is_empty() {
            row.into_any_element()
        } else {
            row.context_menu(project_group_menu(entity, members))
                .into_any_element()
        }
    }

    /// Why this computer's server is not running: without it the list lacks this machine.
    fn render_server_problem(&self, tokens: &Tokens) -> Option<impl IntoElement + use<>> {
        let reason = self.state.network_access()?.server_problem()?.to_owned();
        Some(
            div()
                .id("server-problem")
                .test_support()
                .role(gpui::Role::Alert)
                .aria_label(reason.clone())
                .flex_none()
                .my_2()
                .p_2()
                .rounded_md()
                .text_xs()
                .bg(tokens.warning_surface)
                .text_color(tokens.warning_foreground)
                .child(reason),
        )
    }

    /// The Working or Settled shelf: a header with the count, and the rows when open (or the
    /// open thread alone, so it stays in sight).
    #[allow(clippy::too_many_arguments)]
    fn shelf(
        &self,
        id: &'static str,
        title: &'static str,
        shelf: &SidebarShelf<'_>,
        selected: Option<&ThreadId>,
        now: DateTime<Utc>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let expanded = shelf.expanded;
        div()
            .id(SharedString::from(format!("{id}-shelf")))
            .test_support()
            .flex()
            .flex_col()
            .flex_none()
            .child(
                div()
                    .id(SharedString::from(format!("{id}-header")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(30.))
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(tokens.sidebar_muted_foreground)
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match id {
                            "working" => this.state.toggle_working_expanded(),
                            "snoozed" => this.state.toggle_snoozed_expanded(),
                            _ => this.state.toggle_settled_expanded(),
                        }
                        cx.notify();
                    }))
                    .child(div().font_weight(FontWeight::MEDIUM).child(title))
                    .child(div().flex_1())
                    .child(format!("{}", shelf.count))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronUp
                        })
                        .xsmall(),
                    ),
            )
            .when(!shelf.rows.is_empty(), |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!("{id}-rows")))
                        .flex()
                        .flex_col()
                        .max_h(px(260.))
                        .overflow_y_scroll()
                        .children(
                            shelf
                                .rows
                                .iter()
                                .map(|row| self.thread_row(row, selected, false, now, tokens, cx)),
                        ),
                )
            })
    }

    /// One thread, after T3's row card in two lines: the status dot; the title, the *Done* tag
    /// and the age; under them "project · machine", the branch, the pull request and issue
    /// badges and the provider's mark. While the pointer is over the row the age gives way to its
    /// controls ([`row_controls`]), which cover only the end of the first line's text, never a
    /// badge someone might click.
    fn thread_row(
        &self,
        row: &SidebarRow<'_>,
        selected: Option<&ThreadId>,
        indent: bool,
        now: DateTime<Utc>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let thread = row.thread;
        let id = thread.id.clone();
        let renaming = self
            .inline_rename
            .as_ref()
            .filter(|edit| edit.thread == thread.id)
            .map(|edit| edit.input.clone());
        let pinned = thread.activity.pinned_at.is_some();
        let asleep = thread
            .activity
            .snoozed_until
            .filter(|_| thread.is_snoozed(now));
        let is_selected = selected == Some(&thread.id);
        let menu = self.thread_menu_info(&thread.id).map(Rc::new);
        let issue_rows = self.issue_rows(thread);
        let issue_status = self.state.thread_issue_status(thread);
        let dot = tokens.status_color(row.status);
        let entity = cx.entity();
        let branch = thread
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty());
        let age = div()
            .id(SharedString::from(format!(
                "thread-age-{}",
                thread.id.as_str()
            )))
            .test_support()
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .text_color(tokens.sidebar_muted_foreground)
            .group_hover("thread-row", |s| s.invisible())
            .when(pinned && asleep.is_none(), |d| {
                d.child(Icon::new(IconName::Star).xsmall())
            })
            // A snoozed thread says when it comes back.
            .when(asleep.is_some(), |d| {
                d.child(Icon::new(IconName::Moon).xsmall())
            })
            .child(match asleep {
                Some(until) => snooze::wake_label(until, now),
                None => relative_time(thread.updated_at, now),
            });
        let controls = row_controls(
            row,
            menu.clone(),
            if is_selected {
                tokens.sidebar_row_selected
            } else {
                tokens.sidebar_row_hover
            },
            cx,
        );
        let title = match renaming {
            Some(input) => div()
                .id(SharedString::from(format!(
                    "thread-rename-{}",
                    thread.id.as_str()
                )))
                .test_support()
                .flex_1()
                .min_w_0()
                .key_context("InlineRename")
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(Input::new(&input).small())
                .into_any_element(),
            None => div()
                .id(SharedString::from(format!(
                    "thread-title-{}",
                    thread.id.as_str()
                )))
                .test_support()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(thread.title.clone())
                .into_any_element(),
        };
        let first_line = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(title)
            .when_some(
                thread
                    .activity
                    .running_subagent_count
                    .filter(|&count| count > 0),
                |line, count| {
                    let label = format!(
                        "{count} subagent{} running",
                        if count == 1 { "" } else { "s" },
                    );
                    line.child(
                        div()
                            .id(SharedString::from(format!(
                                "running-subagents-{}",
                                thread.id.as_str()
                            )))
                            .test_support()
                            .role(gpui::Role::Label)
                            .aria_label(label.clone())
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(tokens.info)
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(label.clone())
                                    .build(window, cx)
                            })
                            .child(Icon::new(IconName::Bot).xsmall())
                            .child(count.to_string()),
                    )
                },
            )
            .when(row.done, |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!("done-{}", thread.id.as_str())))
                        .test_support()
                        .flex_none()
                        .px_1p5()
                        .rounded_full()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .bg(tokens.success.opacity(0.15))
                        .text_color(tokens.success_foreground)
                        .child("Done"),
                )
            })
            .child(div().relative().flex_none().child(age).child(controls));
        // The project and the branch share what the line has: each gives up room in proportion
        // to its length, and ends in an ellipsis.
        let provider = thread.model.provider;
        let second_line = div()
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .text_xs()
            .text_color(tokens.sidebar_muted_foreground)
            .when(!row.subtitle.is_empty(), |d| {
                d.child(
                    div()
                        .id(SharedString::from(format!(
                            "thread-subtitle-{}",
                            thread.id.as_str()
                        )))
                        .test_support()
                        .min_w_0()
                        .truncate()
                        .child(row.subtitle.clone()),
                )
            })
            .when_some(branch, |d, branch| {
                d.child(
                    div()
                        .id(SharedString::from(format!(
                            "thread-branch-{}",
                            thread.id.as_str()
                        )))
                        .test_support()
                        .aria_label(format!("Branch {branch}"))
                        .flex()
                        .items_center()
                        .gap_1()
                        .min_w_0()
                        .when(!row.subtitle.is_empty(), |d| d.ml_1())
                        .child(Icon::new(Glyph::GitBranch).xsmall().flex_none())
                        .child(div().min_w_0().truncate().child(branch.to_owned())),
                )
            })
            .child(div().flex_1())
            .children(super::pull_requests::row_badge(
                SharedString::from(format!("pull-request-{}", thread.id.as_str())),
                &thread.pull_requests,
                tokens,
            ))
            .children(super::issues::row_badge(
                SharedString::from(format!("issue-{}", thread.id.as_str())),
                &thread.issues,
                crate::model::issues::badge_label(&thread.issues, issue_status),
                &issue_rows,
                issue_status,
                tokens,
            ))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "thread-provider-{}",
                        thread.id.as_str()
                    )))
                    .test_support()
                    .role(Role::Image)
                    .aria_label(provider.label())
                    .flex_none()
                    .child(super::model_picker::provider_mark(
                        Some(provider),
                        px(12.),
                        tokens.sidebar_muted_foreground,
                    )),
            );
        let element = div()
            .id(SharedString::from(format!("thread-{}", thread.id.as_str())))
            .test_support()
            .group("thread-row")
            .flex()
            .items_center()
            .gap_2()
            .min_h(px(40.))
            .py_1()
            .pl(px(if indent { 30. } else { 10. }))
            .pr_2()
            .rounded_md()
            .cursor_pointer()
            .text_sm()
            .when(is_selected, |d| {
                d.bg(tokens.sidebar_row_selected)
                    .shadow_xs()
                    .text_color(tokens.foreground)
            })
            .when(!is_selected, |d| {
                d.text_color(tokens.sidebar_foreground.opacity(0.85))
                    .hover(|s| s.bg(tokens.sidebar_row_hover))
            })
            .when(thread.archived, |d| d.opacity(0.6))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.select_thread(&id, window, cx);
                if event.click_count() >= 2 {
                    // A double click edits the title in place.
                    this.open_rename_thread(&id, window, cx);
                } else {
                    this.focus.focus(window, cx);
                }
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
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(first_line)
                    .child(second_line),
            );
        match menu {
            Some(info) => element
                .context_menu(thread_menu(entity, info))
                .into_any_element(),
            None => element.into_any_element(),
        }
    }
}

/// What a row offers while the pointer is over it, in place of its age (T3's row controls):
/// snooze and *Settle* in the list, *Un-settle* on the Settled shelf, *Wake* on the Snoozed one,
/// then the thread's actions menu. They go through the same commands as the thread menu, and
/// pressing one does not open the thread.
///
/// They are only see-through while the pointer is elsewhere, never hidden: a screen reader still
/// finds each by name and can press it (`on_click` is the accessible Click). Keyboard users have
/// ⌘⇧S, the palette and the thread menu.
fn row_controls(
    row: &SidebarRow<'_>,
    menu: Option<Rc<ThreadMenu>>,
    backing: Hsla,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let thread = row.thread;
    let key = thread.id.as_str();
    let title = thread.title.as_str();
    let entity = cx.entity();
    let mut controls = div()
        .id(SharedString::from(format!("thread-controls-{key}")))
        .absolute()
        // Taller than the line, so nothing under it (the *Done* tag) shows at its edges.
        .top(px(-6.))
        .right(px(-4.))
        .flex()
        .items_center()
        .gap_0p5()
        .py(px(3.))
        .pl_1()
        .rounded_md()
        .bg(backing)
        .opacity(0.)
        .group_hover("thread-row", |s| s.opacity(1.))
        // The row opens its thread on click; its controls do not.
        .on_click(|_, _, cx| cx.stop_propagation());
    let button = |name: &str| {
        Button::new(SharedString::from(format!("thread-{name}-{key}")))
            .ghost()
            .xsmall()
    };
    match row.triage {
        RowTriage::Open { settle, snooze } => {
            if snooze {
                controls = controls.child(
                    button("snooze")
                        .icon(Icon::new(Glyph::Clock))
                        .accessibility_label(format!("Snooze thread {title}"))
                        .tooltip("Snooze thread")
                        .dropdown_menu(super::manage::snooze_menu(
                            entity.clone(),
                            thread.id.clone(),
                            true,
                        )),
                );
            }
            if settle {
                let id = thread.id.clone();
                controls = controls.child(
                    button("settle")
                        .icon(IconName::Check)
                        .label("Settle")
                        .accessibility_label(format!("Settle thread {title}"))
                        .tooltip("Settle thread (⌘⇧S)")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_thread_settled(&id, true, cx);
                        })),
                );
            }
        }
        RowTriage::Settled => {
            let id = thread.id.clone();
            controls = controls.child(
                button("unsettle")
                    .icon(Icon::new(Glyph::Undo2))
                    .accessibility_label(format!("Un-settle thread {title}"))
                    .tooltip("Un-settle thread")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_thread_settled(&id, false, cx);
                    })),
            );
        }
        RowTriage::Snoozed => {
            let id = thread.id.clone();
            controls = controls.child(
                button("wake")
                    .icon(Icon::new(Glyph::AlarmClockOff))
                    .accessibility_label(format!("Wake thread {title}"))
                    .tooltip("Wake thread now")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.wake_thread(&id, cx);
                    })),
            );
        }
        RowTriage::Archived => {}
    }
    controls.when_some(menu, |d, info| {
        d.child(
            button("menu-button")
                .icon(IconName::Ellipsis)
                .accessibility_label(format!("Thread actions for {title}"))
                .tooltip("Thread actions")
                .dropdown_menu(thread_menu(entity, info)),
        )
    })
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

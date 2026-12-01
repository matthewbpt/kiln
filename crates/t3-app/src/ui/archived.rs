//! Settings → Archive: the archived threads of every connected machine, per project, each with
//! Unarchive and Delete (T3's `ArchivedThreadsPanel`). Archived threads are not in the live
//! sidebar stream, so they are read from each server when Settings opens.

use chrono::Utc;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::sidebar::relative_time;
use crate::theme::ActiveTokens as _;

impl Workspace {
    /// Reads the archive of every connected machine again.
    pub(super) fn refresh_archived(&mut self) {
        for command in self.state.load_archived() {
            self.backend.execute(command);
        }
    }

    /// The *Archive* section of Settings.
    pub(super) fn render_archived_threads(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = *cx.tokens();
        let list = self.state.archived_list();
        let now = Utc::now();
        let empty = list.groups.is_empty();
        let message = if list.loading > 0 && empty {
            Some("Loading archived threads…".to_owned())
        } else if empty && list.failed.is_empty() {
            Some("No archived threads. Archived threads will appear here.".to_owned())
        } else {
            None
        };
        let mut body = div().flex().flex_col().gap_3();
        for group in &list.groups {
            let machine = list
                .several_machines
                .then(|| group.environment.label.clone());
            let rows = group.threads.iter().map(|thread| {
                let (unarchive, delete) = (thread.id.clone(), thread.id.clone());
                let key = thread.id.as_str().to_owned();
                let archived_at = thread.activity.archived_at.unwrap_or(thread.created_at);
                div()
                    .id(SharedString::from(format!("archived-thread-{key}")))
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(thread.title.clone()))
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(tokens.muted_foreground)
                                    .child(format!(
                                        "{}Archived {} ago · Created {} ago",
                                        machine
                                            .as_ref()
                                            .map_or(String::new(), |m| format!("{m} · ")),
                                        relative_time(archived_at, now),
                                        relative_time(thread.created_at, now),
                                    )),
                            ),
                    )
                    .child(
                        Button::new(SharedString::from(format!("unarchive-{key}")))
                            .outline()
                            .small()
                            .label("Unarchive")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.unarchive_archived_thread(&unarchive, window, cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("delete-archived-{key}")))
                            .outline()
                            .small()
                            .danger()
                            .label("Delete")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_delete_archived_thread(&delete, window, cx)
                            })),
                    )
            });
            body = body.child(
                div()
                    .id(SharedString::from(format!(
                        "archived-project-{}",
                        group.project.id.as_str()
                    )))
                    .test_support()
                    .flex()
                    .flex_col()
                    .rounded_lg()
                    .border_1()
                    .border_color(tokens.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .border_b_1()
                            .border_color(tokens.border)
                            .child(Icon::new(IconName::Folder).small())
                            .child(group.project.name.clone()),
                    )
                    .children(rows),
            );
        }
        for (environment, why) in &list.failed {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(tokens.error_foreground)
                    .child(format!(
                        "Could not read the archive of {}: {why}",
                        environment.label
                    )),
            );
        }
        div()
            .id("settings-archive")
            .test_support()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child("ARCHIVE"),
            )
            .when_some(message, |d, message| {
                d.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(message),
                )
            })
            .child(body)
    }

    pub fn unarchive_archived_thread(
        &mut self,
        id: &crate::model::ThreadId,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let command = self.state.unarchive_archived_thread(id);
        self.execute(command);
        cx.notify();
    }
}

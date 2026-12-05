//! The background-work line above the composer (T3's `ThreadNowLine` for
//! `backgroundWorkNowItem`), and its Details (`BackgroundWorkDetails`): each command with the end
//! of its output.

use chrono::Utc;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::background::BackgroundDetail;
use crate::model::timeline::format_duration;
use crate::theme::{ActiveTokens as _, Tokens};

impl Workspace {
    pub(super) fn render_background_work(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.state.selected_thread()?.id.clone();
        let now = self.state.background_work(&thread)?;
        let tokens = *cx.tokens();
        let open = self.state.background_details_open(&thread);
        // T3 never shows less than a second.
        let elapsed = now
            .started_at
            .map(|at| format_duration((Utc::now() - at).num_milliseconds().max(1_000)));
        let line = div()
            .id("background-work")
            .test_support()
            .flex()
            .items_center()
            .gap_1p5()
            .w_full()
            .px_1()
            .text_xs()
            .text_color(tokens.muted_foreground)
            .child(
                Icon::new(if now.commands_only {
                    IconName::SquareTerminal
                } else {
                    IconName::LoaderCircle
                })
                .xsmall(),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(now.title.replace('\n', " ")),
                    )
                    .when_some(now.description, |d, description| {
                        d.child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_color(tokens.muted_foreground.opacity(0.6))
                                .child(description.replace('\n', " ")),
                        )
                    }),
            )
            .when_some(elapsed, |d, elapsed| {
                d.child(
                    div()
                        .id("background-work-elapsed")
                        .test_support()
                        .flex_none()
                        .child(elapsed),
                )
            })
            .child(
                div()
                    .id("background-work-details")
                    .test_support()
                    .flex_none()
                    .cursor_pointer()
                    .text_color(tokens.foreground)
                    .hover(|s| s.underline())
                    .child("Details")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.toggle_background_details(&thread);
                        cx.notify();
                    })),
            );
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .child(line)
                .when(open, |d| {
                    d.child(
                        div()
                            .id("background-work-panel")
                            .flex()
                            .flex_col()
                            .gap_4()
                            .p_3()
                            .rounded_xl()
                            .border_1()
                            .border_color(tokens.border)
                            .bg(tokens.card)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("Background work"),
                            )
                            .children(
                                now.details
                                    .iter()
                                    .map(|detail| detail_section(detail, &tokens)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }
}

/// One task in Details: its title and status, the command, and the end of its output.
fn detail_section(detail: &BackgroundDetail, tokens: &Tokens) -> AnyElement {
    let mono = |text: &str| {
        div()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.muted.opacity(0.2))
            .font_family(crate::theme::mono_font())
            .text_xs()
            .whitespace_normal()
            .child(text.to_owned())
    };
    div()
        .id(SharedString::from(format!(
            "background-detail-{}",
            detail.task_id
        )))
        .test_support()
        .flex()
        .flex_col()
        .gap_2()
        .text_sm()
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child(detail.title.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(detail.status),
                ),
        )
        .when_some(detail.command.as_deref(), |d, command| {
            d.child(mono(command))
        })
        .when_some(detail.output_tail.as_deref(), |d, tail| {
            d.child(
                div()
                    .id(SharedString::from(format!(
                        "background-output-{}",
                        detail.task_id
                    )))
                    .test_support()
                    .font_family(crate::theme::mono_font())
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(tail.to_owned()),
            )
        })
        .into_any_element()
}

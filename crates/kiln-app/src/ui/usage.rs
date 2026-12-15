//! Usage and limits (T3's `ThreadDetailsUsage`, `ComposerUsageLimits`, `UsageLimitRecoveryBanner`):
//! the composer's context chip with a card of the thread's context window and the provider's
//! limit windows, the `/usage-limits` strip above the composer, and the usage-limit banner.
//! Data and rules are `model::usage`.

use chrono::{DateTime, Local, Offset as _, Utc};
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::thread_view::CONTENT_MAX_WIDTH;
use crate::model::ThreadId;
use crate::model::usage::{
    ContextWindow, LimitWindow, ThreadLimits, format_tokens, limit_reached_detail, reset_text,
    resume_detail,
};
use crate::theme::{ActiveTokens as _, Tokens};

pub(super) fn local_offset(now: DateTime<Utc>) -> chrono::FixedOffset {
    now.with_timezone(&Local).offset().fix()
}

/// Red under 10% left, amber under 20% (`limitTone`).
fn limit_color(left: u8, tokens: &Tokens) -> Hsla {
    match left {
        0..=10 => tokens.error,
        11..=20 => tokens.warning,
        _ => tokens.foreground,
    }
}

/// A thin bar filled to `fill` percent, with an optional tick (an even pace, or compaction).
fn bar(fill: f64, tick: Option<f64>, color: Hsla, tokens: &Tokens) -> Div {
    let fill = fill.clamp(0.0, 100.0);
    div()
        .relative()
        .flex_1()
        .min_w(px(48.))
        .h(px(3.))
        .rounded_full()
        .bg(tokens.muted_foreground.opacity(0.3))
        .when(fill > 0.0, |bar| {
            bar.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .rounded_full()
                    .bg(color)
                    .w(relative((fill / 100.0) as f32)),
            )
        })
        .when_some(tick, |bar, tick| {
            bar.child(
                div()
                    .absolute()
                    .top(px(-2.))
                    .bottom(px(-2.))
                    .w(px(1.))
                    .left(relative((tick.clamp(0.0, 100.0) / 100.0) as f32))
                    .bg(tokens.muted_foreground),
            )
        })
}

/// One `label ── bar ── value` row.
fn row(label: String, bar: Div, value: String, tokens: &Tokens) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .h(px(24.))
        .text_xs()
        .child(
            div()
                .w(px(96.))
                .truncate()
                .text_color(tokens.muted_foreground)
                .child(label),
        )
        .child(bar)
        .child(
            div()
                .w(px(56.))
                .text_right()
                .test_text(value.clone())
                .child(value),
        )
}

/// A limit window as a row: room left, with the pace marker.
pub(super) fn limit_row(window: &LimitWindow, now: DateTime<Utc>, tokens: &Tokens) -> Div {
    let left = window.remaining_percent();
    row(
        window.label.clone(),
        bar(
            f64::from(left),
            window.pace_remaining_percent(now).map(f64::from),
            limit_color(left, tokens),
            tokens,
        ),
        format!("{left}% left"),
        tokens,
    )
}

pub(super) fn limit_detail(window: &LimitWindow, now: DateTime<Utc>, tokens: &Tokens) -> Div {
    let mut lines = div()
        .flex()
        .flex_col()
        .text_xs()
        .text_color(tokens.muted_foreground);
    if let (Some(pace), Some(remaining)) = (window.pace(now), window.pace_remaining_percent(now)) {
        lines = lines.child(format!(
            "{} · {remaining}% of the window left",
            pace.label()
        ));
    }
    if let Some(resets) = window.resets_at.filter(|at| *at > now) {
        let text = reset_text(resets, now, local_offset(now));
        lines = lines.child(div().test_text(text.clone()).child(text));
    }
    lines
}

fn context_row(context: &ContextWindow, tokens: &Tokens) -> Div {
    let used = context.used_percent();
    let tone = match used {
        Some(p) if p >= 90.0 => tokens.error,
        Some(p) if p >= 80.0 => tokens.warning,
        _ => tokens.muted_foreground,
    };
    let value = match context.max_tokens {
        Some(max) => format!(
            "{} / {}",
            format_tokens(context.used_tokens),
            format_tokens(max)
        ),
        None => format_tokens(context.used_tokens),
    };
    row(
        "Context".into(),
        used.map_or_else(
            || div().flex_1(),
            |fill| bar(fill, context.compact_tick(), tone, tokens),
        ),
        value,
        tokens,
    )
}

/// The card the context chip shows: the context window, then the provider's limits.
fn details_card(
    context: Option<&ContextWindow>,
    limits: Option<&ThreadLimits>,
    now: DateTime<Utc>,
    tokens: &Tokens,
) -> Div {
    let mut card = div().flex().flex_col().gap_1().w(px(300.));
    if let Some(context) = context {
        card = card.child(context_row(context, tokens));
        if let Some(used) = context.used_percent() {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .child(format!(
                        "{} of {} tokens ({}% used)",
                        context.used_tokens,
                        context.max_tokens.unwrap_or_default(),
                        used.round()
                    )),
            );
        }
    }
    if let Some(limits) = limits {
        card = card.child(limit_rows(limits, now, tokens));
    }
    card
}

fn limit_rows(limits: &ThreadLimits, now: DateTime<Utc>, tokens: &Tokens) -> Div {
    let mut rows = div().flex().flex_col().gap_1();
    if let Some(notice) = limits.limits.notice() {
        return rows.child(
            div()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(notice),
        );
    }
    for window in limits.windows() {
        rows = rows
            .child(limit_row(window, now, tokens))
            .child(limit_detail(window, now, tokens));
    }
    rows
}

impl Workspace {
    /// Once the limits strip opens, asks for a new reading when the one shown is stale.
    pub(super) fn refresh_opened_usage_strip(&self) {
        if let Some(command) = self.state.usage_strip_refresh(Utc::now()) {
            self.backend.execute(command);
        }
    }

    /// The composer footer's context chip: `12k · 6%`, with the card on hover. A click opens the
    /// limits strip. Nothing until the provider has measured the context or reported limits.
    pub(super) fn usage_chip(
        &self,
        thread: &ThreadId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let context = self.state.context_window(thread).cloned();
        let limits = self.state.thread_limits(thread);
        if context.is_none() && limits.is_none() {
            return None;
        }
        let tokens = *cx.tokens();
        let label = match &context {
            Some(c) => match c.used_percent() {
                Some(p) => format!("{} · {}%", format_tokens(c.used_tokens), p.round()),
                None => format_tokens(c.used_tokens),
            },
            None => "Limits".into(),
        };
        let tone = match context.as_ref().and_then(ContextWindow::used_percent) {
            Some(p) if p >= 90.0 => tokens.error,
            Some(p) if p >= 80.0 => tokens.warning,
            _ => tokens.muted_foreground,
        };
        Some(
            div()
                .id("usage-chip-tooltip")
                .child(
                    Button::new("usage-chip")
                        .accessibility_id("usage-chip")
                        .accessibility_label(format!("Context and usage limits, {label}"))
                        .aria_expanded(self.state.usage_strip_open())
                        .ghost()
                        .small()
                        .compact()
                        .label(label)
                        .text_color(tone)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.toggle_usage_strip();
                            this.refresh_opened_usage_strip();
                            cx.notify();
                        })),
                )
                .tooltip(move |window, cx| {
                    let (context, limits) = (context.clone(), limits.clone());
                    gpui_kit::component::tooltip::Tooltip::element(move |_, _| {
                        details_card(context.as_ref(), limits.as_ref(), Utc::now(), &tokens)
                    })
                    .build(window, cx)
                })
                .into_any_element(),
        )
    }

    /// The `/usage-limits` strip above the composer: every window of the thread's provider.
    pub(super) fn render_usage_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.state.usage_strip_open() {
            return None;
        }
        let thread = self.state.selected_thread()?.id.clone();
        let context = self.state.context_window(&thread);
        let limits = self.state.thread_limits(&thread);
        if limits.is_none() && context.is_none() {
            return None;
        }
        let tokens = *cx.tokens();
        let now = Utc::now();
        let dismiss_label = if limits.is_some() {
            "Dismiss usage limits"
        } else {
            "Dismiss context usage"
        };
        let title = limits.as_ref().map_or_else(
            || "Context usage".to_owned(),
            |limits| match limits.limits.checked_at {
                Some(at) => format!(
                    "Usage limits · {} · checked {} ago",
                    limits.provider,
                    crate::model::usage::format_duration((now - at).num_milliseconds())
                ),
                None => format!("Usage limits · {}", limits.provider),
            },
        );
        Some(
            div()
                .id("usage-strip")
                .test_support()
                .flex()
                .flex_col()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .p_3()
                .rounded_xl()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.card)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::Info).small())
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .test_text(title.clone())
                                .child(title),
                        )
                        .child(
                            Button::new("usage-strip-dismiss")
                                .ghost()
                                .small()
                                .icon(IconName::Close)
                                .accessibility_label(dismiss_label)
                                .tooltip(dismiss_label)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.toggle_usage_strip();
                                    cx.notify();
                                })),
                        ),
                )
                .children(context.map(|context| context_row(context, &tokens)))
                .children(
                    limits
                        .as_ref()
                        .map(|limits| limit_rows(limits, now, &tokens)),
                )
                .into_any_element(),
        )
    }

    /// `Usage limit reached`, above the composer, when the thread's last run stopped on one.
    pub(super) fn render_usage_limit_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.state.selected_thread()?;
        let activity = &thread.activity;
        if !activity.usage_limited || activity.run_active {
            return None;
        }
        let tokens = *cx.tokens();
        let now = Utc::now();
        let offset = local_offset(now);
        let resumes = activity
            .resumes_at
            .and_then(|at| resume_detail(at, now, offset));
        let scheduled = resumes.is_some();
        let detail = resumes
            .unwrap_or_else(|| limit_reached_detail(activity.usage_limit_reset_at, now, offset));
        Some(
            div()
                .id("usage-limit-banner")
                .test_support()
                .flex()
                .items_center()
                .gap_2()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .px_3()
                .py_2()
                .rounded_xl()
                .border_1()
                .border_color(tokens.warning)
                .bg(tokens.warning_surface)
                .text_sm()
                .text_color(tokens.warning_foreground)
                .child(Icon::new(IconName::TriangleAlert).small())
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Usage limit reached"),
                )
                .child(
                    div()
                        .id(if scheduled {
                            "usage-limit-resumes"
                        } else {
                            "usage-limit-reset"
                        })
                        .test_support()
                        .text_color(tokens.muted_foreground)
                        .child(detail),
                )
                .into_any_element(),
        )
    }
}

impl Workspace {
    /// Screenshot hook: `strip` opens the limits strip.
    pub fn usage_for_screenshot(&mut self, what: &str, cx: &mut Context<Self>) {
        if what == "strip" && !self.state.usage_strip_open() {
            self.state.toggle_usage_strip();
        }
        if what != "strip" {
            self.usage_page_for_screenshot(what, cx);
        }
        cx.notify();
    }
}

//! Settings → Usage (T3's `UsagePage`): spend, tokens and subscription limits across the app's
//! environments. What to draw is `model::usage_page`; this renders it. Every control is a
//! `Button`, so pointer, keyboard and accessible Click share one handler.

use chrono::Utc;
use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::{Disableable as _, IconName, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_client::usage::{Period, local_time_zone};
use kiln_protocol::usage::UsageProviderKind;

use super::backdrop::backdrop;
use super::usage::{limit_detail, limit_row, local_offset};
use super::{UsagePeriod, Workspace};
use crate::model::Command;
use crate::model::settings_nav::SettingsSection;
use crate::model::usage::reset_text;
use crate::model::usage_page::{
    Body, Breakdown, Chart, LimitsView, ModelDetail, Overview, PageEnvironment, ShareBar, Table,
    UsageMetric, UsagePage, UsageView, provider_label,
};
use crate::theme::{ActiveTokens as _, Tokens};

/// Which of the header's filter lists is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UsageFilter {
    Environments,
    Providers,
}

/// T3's colour for a provider. Always shown beside its name.
fn provider_color(provider: UsageProviderKind, tokens: &Tokens) -> Hsla {
    let hex = |value: u32| -> Hsla { rgb(value).into() };
    match provider {
        UsageProviderKind::Codex => tokens.foreground,
        UsageProviderKind::Claude => hex(0xd97757),
        UsageProviderKind::Grok => tokens.foreground.opacity(0.72),
        UsageProviderKind::Cursor => hex(0x8b8b8b),
        UsageProviderKind::Opencode => hex(0x5b9bbd),
        UsageProviderKind::Antigravity => hex(0x8c7bd1),
        UsageProviderKind::Pi => hex(0x4d9f8a),
        UsageProviderKind::Muse => hex(0x0866ff),
    }
}

fn swatch(color: Hsla) -> Div {
    div().flex_none().size(px(8.)).rounded_full().bg(color)
}

fn muted(text: impl Into<SharedString>, tokens: &Tokens) -> Div {
    let text: SharedString = text.into();
    div()
        .text_xs()
        .text_color(tokens.muted_foreground)
        .child(text)
}

fn section_title(text: &'static str) -> Div {
    div().text_sm().font_weight(FontWeight::MEDIUM).child(text)
}

/// Text a test can read.
fn text(value: &str) -> impl IntoElement {
    let value: SharedString = value.to_owned().into();
    div().test_text(value.clone()).child(value)
}

impl Workspace {
    fn usage_environments(&self) -> Vec<PageEnvironment> {
        self.state
            .environments()
            .iter()
            .map(|environment| PageEnvironment {
                id: environment.id.clone(),
                label: environment.label.clone(),
                connection: environment.connection,
                providers: self.state.catalog_for(&environment.id).instances().to_vec(),
            })
            .collect()
    }

    fn usage_visible(&self) -> bool {
        self.settings_open && self.settings_nav.selected() == SettingsSection::Usage
    }

    /// Runs a page intent and sends what it asks for.
    fn usage_intent(
        &mut self,
        intent: impl FnOnce(&mut UsagePage, &[PageEnvironment]) -> Option<Command>,
        cx: &mut Context<Self>,
    ) {
        let environments = self.usage_environments();
        let command = intent(&mut self.usage, &environments);
        self.execute(command);
        cx.notify();
    }

    /// Settings turned to Usage.
    pub(super) fn usage_shown(&mut self, cx: &mut Context<Self>) {
        self.usage_filter = None;
        self.usage.close_model();
        if self.usage_visible() {
            self.usage_intent(
                |page, environments| page.show(environments, Utc::now(), &local_time_zone()),
                cx,
            );
        }
    }

    /// An environment may have connected since the page was shown.
    pub(super) fn usage_follow_environments(&mut self) {
        if self.usage_visible() {
            let environments = self.usage_environments();
            let command = self.usage.ask(&environments);
            self.execute(command);
        }
    }

    pub(super) fn toggle_usage(
        &mut self,
        _: &super::ToggleUsage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.usage_visible() {
            self.close_settings(window, cx);
        } else {
            self.palette = None;
            self.open_settings_at(SettingsSection::Usage, window, cx);
        }
    }

    pub(super) fn usage_period_shortcut(
        &mut self,
        action: &UsagePeriod,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(&period) = Period::ALL.get(action.0) else {
            return;
        };
        if self.usage_visible() && self.usage.preferences().metric != UsageMetric::Limits {
            self.set_usage_period(period, cx);
        }
    }

    fn set_usage_period(&mut self, period: Period, cx: &mut Context<Self>) {
        self.usage_intent(
            |page, environments| {
                page.set_period(period, environments, Utc::now(), &local_time_zone())
            },
            cx,
        );
        self.save_preferences(cx);
    }

    fn set_usage_metric(&mut self, metric: UsageMetric, cx: &mut Context<Self>) {
        self.usage_intent(
            |page, environments| {
                page.set_metric(metric, environments, Utc::now(), &local_time_zone())
            },
            cx,
        );
        self.save_preferences(cx);
    }

    fn open_usage_model_for_screenshot(&mut self, model: &str, cx: &mut Context<Self>) {
        let provider = if model.starts_with("claude") {
            UsageProviderKind::Claude
        } else {
            UsageProviderKind::Codex
        };
        self.usage.open_model(provider, model.to_owned());
        cx.notify();
    }

    /// `--usage cost|tokens|limits|day|model:NAME` for screenshots.
    pub(super) fn usage_page_for_screenshot(&mut self, what: &str, cx: &mut Context<Self>) {
        match what {
            "cost" => self.set_usage_metric(UsageMetric::Cost, cx),
            "tokens" => self.set_usage_metric(UsageMetric::Tokens, cx),
            "limits" => self.set_usage_metric(UsageMetric::Limits, cx),
            "day" => self.usage.set_breakdown(Breakdown::Time),
            "24h" => self.set_usage_period(Period::Day, cx),
            other => {
                if let Some(model) = other.strip_prefix("model:") {
                    self.open_usage_model_for_screenshot(model, cx);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn settings_usage(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tokens = *cx.tokens();
        let view = self.usage.view(&self.usage_environments(), Utc::now());
        let body = match &view.body {
            Body::Message(lines) => div()
                .id("usage-message")
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .py_8()
                .items_center()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .children(lines.iter().map(|line| text(line)))
                .into_any_element(),
            Body::Loading => div()
                .id("usage-loading")
                .test_support()
                .role(Role::Status)
                .aria_label("Loading usage")
                .flex()
                .flex_col()
                .gap_4()
                .children(
                    [64., 200., 48., 120.]
                        .map(|height| div().h(px(height)).w_full().rounded_md().bg(tokens.muted)),
                )
                .into_any_element(),
            Body::Overview(overview) => self.usage_overview(overview, view.metric, cx),
            Body::Limits(limits) => usage_limits(limits, &tokens),
        };
        div()
            .id("usage-page")
            .test_support()
            .flex()
            .flex_col()
            .gap_4()
            .child(self.usage_header(&view, cx))
            .children(
                view.access
                    .iter()
                    .map(|line| div().text_sm().text_color(tokens.warning).child(text(line))),
            )
            .child(body)
            .into_any_element()
    }

    fn usage_header(&mut self, view: &UsageView, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        let open = self.usage_filter;
        let filter_button = |id: &'static str,
                             filter: UsageFilter,
                             label: String,
                             name: String,
                             cx: &mut Context<Self>| {
            Button::new(id)
                .small()
                .outline()
                .label(label)
                .icon(IconName::ChevronDown)
                .accessibility_label(name)
                .aria_expanded(open == Some(filter))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.usage_filter = (this.usage_filter != Some(filter)).then_some(filter);
                    cx.notify();
                }))
        };
        let hidden = view.providers.iter().filter(|p| !p.selected).count();
        let providers_label = if hidden == 0 {
            "All providers".to_owned()
        } else {
            format!(
                "{} of {}",
                view.providers.len() - hidden,
                view.providers.len()
            )
        };
        let environments = filter_button(
            "usage-env-filter",
            UsageFilter::Environments,
            view.environments_label.clone(),
            format!("Environments: {}", view.environments_label),
            cx,
        );
        let providers = filter_button(
            "usage-provider-filter",
            UsageFilter::Providers,
            providers_label.clone(),
            format!("Providers: {providers_label}"),
            cx,
        );

        let segment = |id: String, label: &'static str, name: String, selected: bool| {
            let button = Button::new(SharedString::from(id))
                .small()
                .label(label)
                .accessibility_label(name)
                .selected(selected)
                .toggled(selected);
            if selected {
                button.primary()
            } else {
                button.outline()
            }
        };
        let limits = view.metric == UsageMetric::Limits;
        let periods = div()
            .id("usage-periods")
            .test_support()
            .role(Role::Group)
            .aria_label("Usage period")
            .flex()
            .gap_1()
            .children(Period::ALL.into_iter().map(|period| {
                segment(
                    format!("usage-period-{}", period.days()),
                    period.label(),
                    period.label().to_owned(),
                    view.period == period,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_usage_period(period, cx)))
            }));
        let metrics = div()
            .id("usage-metrics")
            .test_support()
            .role(Role::Group)
            .aria_label("Usage metric")
            .flex()
            .gap_1()
            .children(UsageMetric::ALL.into_iter().map(|metric| {
                segment(
                    format!("usage-metric-{}", metric.wire()),
                    metric.label(),
                    metric.label().to_owned(),
                    view.metric == metric,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_usage_metric(metric, cx)))
            }));
        let refresh_name = if limits {
            "Refresh limits"
        } else {
            "Refresh usage"
        };
        let refresh = Button::new("usage-refresh")
            .small()
            .outline()
            .icon(IconName::Redo)
            .accessibility_label(refresh_name)
            .tooltip(refresh_name)
            .disabled(view.refreshing)
            .on_click(cx.listener(|this, _, _, cx| {
                this.usage_intent(
                    |page, environments| page.refresh(environments, Utc::now(), &local_time_zone()),
                    cx,
                )
            }));

        let list = open.map(|filter| {
            let item = |id: String, label: String, detail: Option<String>, selected: bool| {
                let name = match &detail {
                    Some(detail) => format!("{label}, {detail}"),
                    None => label.clone(),
                };
                let label = match detail {
                    Some(detail) => format!("{label} · {detail}"),
                    None => label,
                };
                let button = Button::new(SharedString::from(id))
                    .small()
                    .ghost()
                    .label(label)
                    .accessibility_label(name)
                    .toggled(selected);
                if selected {
                    button.icon(IconName::Check)
                } else {
                    button.icon(IconName::Minus)
                }
            };
            let items: Vec<Button> = match filter {
                UsageFilter::Environments => view
                    .environments
                    .iter()
                    .map(|environment| {
                        let id = environment.id.clone();
                        item(
                            format!("usage-env-{}", id.as_str()),
                            environment.label.clone(),
                            Some(environment.status.clone()),
                            environment.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.usage_intent(
                                |page, environments| page.toggle_environment(&id, environments),
                                cx,
                            )
                        }))
                    })
                    .collect(),
                UsageFilter::Providers => view
                    .providers
                    .iter()
                    .map(|option| {
                        let provider = option.provider;
                        item(
                            format!("usage-provider-{}", provider.as_str()),
                            provider_label(provider).to_owned(),
                            None,
                            option.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.usage.toggle_provider(provider);
                            this.save_preferences(cx);
                            cx.notify();
                        }))
                    })
                    .collect(),
            };
            div()
                .flex()
                .flex_col()
                .items_start()
                .p_1()
                .rounded_md()
                .border_1()
                .border_color(tokens.border)
                .when(items.is_empty(), |d| {
                    d.child(muted("No providers to filter yet.", &tokens))
                })
                .children(items)
        });

        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(environments)
                    .child(providers)
                    .children(view.date_range.as_ref().map(|range| {
                        div()
                            .id("usage-range")
                            .test_support()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child(text(range))
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(metrics)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .when(!limits, |d| d.child(periods))
                            .child(refresh),
                    ),
            )
            .children(list)
    }

    fn usage_overview(
        &mut self,
        overview: &Overview,
        metric: UsageMetric,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = *cx.tokens();
        let summary = div()
            .flex()
            .flex_col()
            .gap_3()
            .w(px(220.))
            .flex_grow(1.)
            .child(
                div()
                    .id("usage-total")
                    .test_support()
                    .text_2xl()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(text(&overview.total)),
            )
            .child(muted(overview.subtitle.clone(), &tokens))
            .children(overview.unpriced.as_ref().map(|notice| {
                div()
                    .text_xs()
                    .text_color(tokens.warning)
                    .child(text(notice))
            }))
            .children(overview.providers.iter().map(|row| {
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .child(swatch(provider_color(row.provider, &tokens)))
                            .child(provider_label(row.provider))
                            .child(muted(row.sessions.clone(), &tokens))
                            .child(div().flex_1().text_right().child(text(&row.value))),
                    )
                    .child(muted(row.detail.clone(), &tokens))
            }));
        let chart = div()
            .flex()
            .flex_col()
            .flex_grow(1.)
            .w(px(400.))
            .min_w(px(280.))
            .child(usage_chart("usage-chart", &overview.chart, &tokens));

        let totals =
            div()
                .flex()
                .flex_wrap()
                .gap_x_6()
                .gap_y_2()
                .children(overview.totals.iter().map(|(label, value)| {
                    div()
                        .flex()
                        .flex_col()
                        .child(muted(*label, &tokens))
                        .child(div().text_sm().child(text(value)))
                }));

        let time = overview.time_heading;
        let toggle = |id: &'static str, label: &'static str, cut: Breakdown| {
            let selected = overview.breakdown == cut;
            let button = Button::new(id)
                .small()
                .label(label)
                .accessibility_label(format!("Break down by {}", label.to_lowercase()))
                .selected(selected)
                .toggled(selected);
            if selected {
                button.primary()
            } else {
                button.outline()
            }
        };
        let breakdown = div()
            .flex()
            .items_center()
            .justify_between()
            .child(section_title("Breakdown"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(
                        toggle("usage-breakdown-model", "Model", Breakdown::Model).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.usage.set_breakdown(Breakdown::Model);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        toggle("usage-breakdown-time", time, Breakdown::Time).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.usage.set_breakdown(Breakdown::Time);
                                cx.notify();
                            }),
                        ),
                    ),
            );

        div()
            .id("usage-overview")
            .test_support()
            .flex()
            .flex_col()
            .gap_5()
            .when(overview.dimmed, |d| d.opacity(0.5))
            .children((!overview.notices.is_empty()).then(|| {
                div()
                    .id("usage-notices")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_xs()
                    .text_color(tokens.muted_foreground)
                    .children(overview.notices.iter().map(|notice| text(notice)))
            }))
            .child(div().flex().flex_wrap().gap_5().child(summary).child(chart))
            .when(overview.empty, |d| {
                d.child(
                    div()
                        .id("usage-empty")
                        .test_support()
                        .text_sm()
                        .text_color(tokens.muted_foreground)
                        .child(text("No activity in this window.")),
                )
            })
            .child(section_title("Totals"))
            .child(totals)
            .children(overview.shares.iter().map(|bar| share_bar(bar, &tokens)))
            .child(breakdown)
            .child(self.usage_table(&overview.table, metric, cx))
            .into_any_element()
    }

    fn usage_table(&mut self, table: &Table, metric: UsageMetric, cx: &mut Context<Self>) -> Div {
        let tokens = *cx.tokens();
        let cell = |width: f32, value: &str| div().w(px(width)).text_right().child(text(value));
        let rows = div().flex().flex_col().text_xs();
        match table {
            Table::Models(models) => rows
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .px_2()
                        .text_color(tokens.muted_foreground)
                        .child(div().w(px(24.)).child("#"))
                        .child(div().flex_1().child("Model"))
                        .child(cell(72., "Cost"))
                        .child(cell(56., "Share"))
                        .child(cell(64., "Tokens")),
                )
                .children(models.iter().enumerate().map(|(index, row)| {
                    let (provider, model) = (row.provider, row.model.clone());
                    let mut name = format!(
                        "{}, {}: cost {}, {} tokens",
                        row.model,
                        provider_label(provider),
                        row.cost,
                        row.tokens
                    );
                    if !row.share.is_empty() {
                        let of = if metric == UsageMetric::Tokens {
                            "tokens"
                        } else {
                            "cost"
                        };
                        name.push_str(&format!(", {} of {of}", row.share));
                    }
                    Button::new(SharedString::from(format!(
                        "usage-model-{}-{}",
                        provider.as_str(),
                        row.model
                    )))
                    .ghost()
                    .w_full()
                    .h(px(36.))
                    .accessibility_label(name)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.usage.open_model(provider, model.clone());
                        // The row loses focus to the dialog; Escape must still arrive.
                        this.settings_focus.focus(window, cx);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_xs()
                                    .child(
                                        div()
                                            .w(px(24.))
                                            .text_color(tokens.muted_foreground)
                                            .child((index + 1).to_string()),
                                    )
                                    .child(swatch(provider_color(provider, &tokens)))
                                    .child(
                                        div().flex_1().min_w_0().truncate().child(text(&row.model)),
                                    )
                                    .child(cell(72., &row.cost))
                                    .child(cell(56., &row.share))
                                    .child(cell(64., &row.tokens)),
                            )
                            .child(
                                div()
                                    .ml(px(32.))
                                    .h(px(2.))
                                    .rounded_full()
                                    .w(relative(row.bar as f32 * 0.9))
                                    .bg(provider_color(provider, &tokens)),
                            ),
                    )
                })),
            Table::Time {
                heading,
                columns,
                rows: periods,
            } => rows
                .child(time_header(heading, columns, &tokens))
                .children(periods.iter().map(|period| {
                    div()
                        .flex()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .child(div().flex_1().child(text(&period.label)))
                        .children(period.costs.iter().map(|cost| cell(84., cost)))
                        .child(cell(72., &period.total))
                        .child(cell(64., &period.tokens))
                })),
        }
    }

    /// The open model's detail, over Settings.
    pub(super) fn render_usage_model(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.usage_visible() || !self.usage.model_open() {
            return None;
        }
        let view = self.usage.view(&self.usage_environments(), Utc::now());
        let Body::Overview(overview) = view.body else {
            return None;
        };
        let detail = overview.model?;
        let tokens = *cx.tokens();
        let close = cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.usage.close_model();
            cx.notify();
        });
        Some(
            backdrop(
                "usage-model-backdrop",
                px(72.),
                model_card(&detail, &tokens).child(
                    div().absolute().top_2().right_2().child(
                        Button::new("usage-model-close")
                            .small()
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label("Close model detail")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.usage.close_model();
                                this.settings_focus.focus(window, cx);
                                cx.notify();
                            })),
                    ),
                ),
                close,
            )
            .into_any_element(),
        )
    }
}

/// The heading row of the table by day or hour.
fn time_header(heading: &'static str, columns: &[UsageProviderKind], tokens: &Tokens) -> Div {
    let cell = |width: f32, value: &'static str| div().w(px(width)).text_right().child(value);
    div()
        .flex()
        .gap_2()
        .px_2()
        .text_color(tokens.muted_foreground)
        .child(div().flex_1().child(heading))
        .children(
            columns
                .iter()
                .map(|provider| cell(84., provider_label(*provider))),
        )
        .child(cell(72., "Total"))
        .child(cell(64., "Tokens"))
}

fn model_card(detail: &ModelDetail, tokens: &Tokens) -> impl ParentElement + IntoElement + use<> {
    div()
        .id("usage-model-detail")
        .test_support()
        .role(Role::Dialog)
        .aria_label(format!("{} usage", detail.model))
        .relative()
        .w(px(560.))
        .max_w_full()
        .flex()
        .flex_col()
        .gap_4()
        .p_5()
        .rounded_lg()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.popover)
        .text_color(tokens.foreground)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(text(&detail.model)),
                )
                .child(muted(detail.description.clone(), tokens)),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_6()
                .children(detail.stats.iter().map(|(label, value)| {
                    div()
                        .flex()
                        .flex_col()
                        .child(muted(*label, tokens))
                        .child(div().text_sm().child(text(value)))
                })),
        )
        .child(usage_chart("usage-model-chart", &detail.chart, tokens))
        .children(detail.shares.iter().map(|bar| share_bar(bar, tokens)))
        .children(
            detail
                .footer
                .as_ref()
                .map(|footer| muted(footer.clone(), tokens)),
        )
}

/// A line over a faint area per provider, each from zero.
fn usage_chart(id: &'static str, chart: &Chart, tokens: &Tokens) -> impl IntoElement + use<> {
    let series = chart.series.clone();
    let colors: Vec<Hsla> = series.iter().map(|p| provider_color(*p, tokens)).collect();
    let mut area = AreaChart::new(chart.points.clone())
        .id(SharedString::from(format!("{id}-plot")))
        .appear(false)
        .x(|point| SharedString::from(point.label.clone()))
        .tick_margin((chart.points.len() / 6).max(1))
        .y_axis(true)
        .y_tick_count(4);
    let metric = chart.metric;
    area = area.y_tick_format(move |value| match metric {
        UsageMetric::Tokens => kiln_client::usage::format::tokens(value),
        _ => kiln_client::usage::format::usd(value),
    });
    for (index, color) in colors.iter().enumerate() {
        area = area
            .y(move |point: &crate::model::usage_page::ChartPoint| point.values[index])
            .stroke(*color)
            .fill(color.opacity(0.08))
            .linear();
    }
    let foreground = tokens.foreground;
    let area = area.tooltip_content(move |point, _, _| {
        let row = |color: Option<Hsla>, label: &'static str, value: &str| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(color.map(swatch))
                .child(div().flex_1().child(label))
                .child(value.to_owned())
        };
        div()
            .flex()
            .flex_col()
            .min_w(px(160.))
            .text_xs()
            .text_color(foreground)
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(point.title.clone()),
            )
            .children(series.iter().zip(&colors).zip(&point.texts).map(
                |((provider, color), value)| row(Some(*color), provider_label(*provider), value),
            ))
            .child(row(None, "Total", &point.total))
    });
    div()
        .id(id)
        .test_support()
        .role(Role::Image)
        .aria_label(chart.summary.clone())
        .h(px(200.))
        .w_full()
        .when(!chart.series.is_empty(), |d| d.child(area))
}

fn share_bar(bar: &ShareBar, tokens: &Tokens) -> Div {
    let color = |shade: f32| tokens.foreground.opacity(shade);
    let name = bar
        .segments
        .iter()
        .map(|s| format!("{} {} ({})", s.label, s.value, s.percent))
        .collect::<Vec<_>>()
        .join(", ");
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .justify_between()
                .child(section_title(bar.title))
                .children(bar.aside.clone().map(|aside| muted(aside, tokens))),
        )
        .child(
            div()
                .id(bar.title)
                .test_support()
                .role(Role::Image)
                .aria_label(format!("{}: {name}", bar.title))
                .flex()
                .h(px(8.))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .children(bar.segments.iter().map(|s| {
                    div()
                        .h_full()
                        .w(relative(s.share as f32))
                        .bg(color(s.shade))
                })),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x_4()
                .gap_y_1()
                .children(bar.segments.iter().map(|segment| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .child(swatch(color(segment.shade)))
                        .child(segment.label)
                        .child(text(&segment.value))
                        .child(muted(segment.percent.clone(), tokens))
                })),
        )
}

fn usage_limits(limits: &LimitsView, tokens: &Tokens) -> AnyElement {
    let now = Utc::now();
    div()
        .id("usage-limits")
        .test_support()
        .flex()
        .flex_col()
        .gap_5()
        .children(limits.empty.map(|empty| {
            div()
                .py_8()
                .flex()
                .justify_center()
                .text_sm()
                .text_color(tokens.muted_foreground)
                .child(text(empty))
        }))
        .children(limits.accounts.iter().enumerate().map(|(index, account)| {
            let checked = account.checked_at.map(|at| {
                let age = (now - at).num_milliseconds().max(0);
                if age < 60_000 {
                    "Checked just now".to_owned()
                } else {
                    format!("Checked {} ago", crate::model::usage::format_duration(age))
                }
            });
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .children(account.provider.map(|p| swatch(provider_color(p, tokens))))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(text(&account.title)),
                        )
                        .child(muted(account.subtitle.clone(), tokens))
                        .child(div().flex_1())
                        .children(checked.map(|c| muted(c, tokens))),
                )
                .children(account.notice.as_ref().map(|notice| {
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(text(notice))
                }))
                .children(account.windows.iter().map(|window| {
                    let mut name = format!(
                        "{} {}: {}% left",
                        account.title,
                        window.label,
                        window.remaining_percent()
                    );
                    if let Some(resets) = window.resets_at.filter(|at| *at > now) {
                        name.push_str(&format!(", {}", reset_text(resets, now, local_offset(now))));
                    }
                    div()
                        .id(SharedString::from(format!(
                            "usage-limit-{index}-{}",
                            window.id
                        )))
                        .test_support()
                        .role(Role::Meter)
                        .aria_label(name)
                        .flex()
                        .flex_col()
                        .child(limit_row(window, now, tokens))
                        .child(limit_detail(window, now, tokens))
                }))
        }))
        .into_any_element()
}

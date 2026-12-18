//! Settings → Usage: what the page is showing, what it must ask the environments for, and
//! everything it draws (T3's `UsagePage`). The view only renders [`UsageView`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use kiln_client::usage::format;
use kiln_client::usage::merge::{
    EnvironmentUsage, MergedUsage, ModelTotals, PeriodTotals, merge_usage,
};
use kiln_client::usage::{Period, Reading, UsageFailure, window};
use kiln_protocol::usage::{
    UsageProviderKind, UsageResolution, UsageSummary, UsageSummaryInput, UsageTokenTotals,
};
use serde_json::{Value, json};

use super::catalog::ProviderInstance;
use super::usage::{LimitWindow, Unavailable, UsageLimits};
use super::{Command, ConnectionState, EnvironmentId};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsageMetric {
    Cost,
    Tokens,
    #[default]
    Limits,
}

impl UsageMetric {
    pub const ALL: [UsageMetric; 3] = [Self::Cost, Self::Tokens, Self::Limits];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Cost => "cost",
            Self::Tokens => "tokens",
            Self::Limits => "limits",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cost => "Cost",
            Self::Tokens => "Tokens",
            Self::Limits => "Limits",
        }
    }
}

/// How the breakdown table is cut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Breakdown {
    #[default]
    Model,
    /// By day, or by hour over the past 24 hours.
    Time,
}

/// The providers in the order T3 presents them.
pub const PROVIDERS: [UsageProviderKind; 9] = [
    UsageProviderKind::Codex,
    UsageProviderKind::Claude,
    UsageProviderKind::Grok,
    UsageProviderKind::Cursor,
    UsageProviderKind::Opencode,
    UsageProviderKind::Antigravity,
    UsageProviderKind::Pi,
    UsageProviderKind::Muse,
    UsageProviderKind::Vibe,
];

pub fn provider_label(kind: UsageProviderKind) -> &'static str {
    match kind {
        UsageProviderKind::Codex => "Codex",
        UsageProviderKind::Claude => "Claude Code",
        UsageProviderKind::Grok => "Grok",
        UsageProviderKind::Cursor => "Cursor",
        UsageProviderKind::Opencode => "OpenCode",
        UsageProviderKind::Antigravity => "Antigravity",
        UsageProviderKind::Pi => "Pi",
        UsageProviderKind::Muse => "Muse Code",
        UsageProviderKind::Vibe => "Mistral Vibe",
    }
}

/// The usage provider a driver's limits belong to.
pub fn provider_of_driver(driver: &str) -> Option<UsageProviderKind> {
    match driver {
        "claudeAgent" => Some(UsageProviderKind::Claude),
        "antigravity" | "antigravityCli" => Some(UsageProviderKind::Antigravity),
        other => PROVIDERS.into_iter().find(|kind| kind.as_str() == other),
    }
}

/// What is remembered across launches.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UsagePagePreferences {
    pub metric: UsageMetric,
    pub period: Period,
    pub hidden_providers: BTreeSet<UsageProviderKind>,
}

impl UsagePagePreferences {
    pub fn to_json(&self) -> Value {
        json!({
            "metric": self.metric.wire(),
            "windowDays": self.period.days(),
            "hiddenProviders": self.hidden_providers.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Self {
        Self {
            metric: UsageMetric::ALL
                .into_iter()
                .find(|m| value["metric"] == m.wire())
                .unwrap_or_default(),
            period: value["windowDays"]
                .as_u64()
                .and_then(Period::from_days)
                .unwrap_or_default(),
            hidden_providers: value["hiddenProviders"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| PROVIDERS.into_iter().find(|p| *name == p.as_str()))
                .collect(),
        }
    }
}

/// An environment as the page needs it.
#[derive(Clone, Debug)]
pub struct PageEnvironment {
    pub id: EnvironmentId,
    pub label: String,
    pub connection: ConnectionState,
    pub providers: Vec<ProviderInstance>,
}

// --- What the page draws ------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct EnvironmentOption {
    pub id: EnvironmentId,
    pub label: String,
    pub selected: bool,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderOption {
    pub provider: UsageProviderKind,
    pub selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageView {
    pub metric: UsageMetric,
    pub period: Period,
    pub environments_label: String,
    pub environments: Vec<EnvironmentOption>,
    pub providers: Vec<ProviderOption>,
    /// `Nov 11 to Dec 10`.
    pub date_range: Option<String>,
    pub refreshing: bool,
    /// Lines asking for usage access to be allowed.
    pub access: Vec<String>,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// Nothing to show, and why.
    Message(Vec<String>),
    Loading,
    Overview(Box<Overview>),
    Limits(LimitsView),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRow {
    pub provider: UsageProviderKind,
    pub sessions: String,
    pub value: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChartPoint {
    pub label: String,
    pub title: String,
    /// One per series, in the chart's order.
    pub values: Vec<f64>,
    /// Those values as text.
    pub texts: Vec<String>,
    pub total: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Chart {
    pub series: Vec<UsageProviderKind>,
    pub points: Vec<ChartPoint>,
    /// The chart in words, for those who cannot see it.
    pub summary: String,
    pub metric: UsageMetric,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub label: &'static str,
    pub value: String,
    pub percent: String,
    pub share: f64,
    /// How strongly it is shaded, 0–1.
    pub shade: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ShareBar {
    pub title: &'static str,
    pub segments: Vec<Segment>,
    pub aside: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelRow {
    pub provider: UsageProviderKind,
    pub model: String,
    pub cost: String,
    /// Empty when unknown.
    pub share: String,
    pub tokens: String,
    /// Against the largest row, 0–1.
    pub bar: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimeRow {
    pub label: String,
    /// The row in words, each provider in the metric the chart draws.
    pub spoken: String,
    /// One per column.
    pub costs: Vec<String>,
    pub total: String,
    pub tokens: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Table {
    Models(Vec<ModelRow>),
    Time {
        heading: &'static str,
        columns: Vec<UsageProviderKind>,
        rows: Vec<TimeRow>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Overview {
    /// Figures of the previous period, while the new one is read.
    pub dimmed: bool,
    pub notices: Vec<String>,
    pub total: String,
    pub subtitle: String,
    pub unpriced: Option<String>,
    pub providers: Vec<ProviderRow>,
    pub chart: Chart,
    pub totals: Vec<(&'static str, String)>,
    pub shares: Vec<ShareBar>,
    pub breakdown: Breakdown,
    /// `Day` or `Hour`.
    pub time_heading: &'static str,
    pub table: Table,
    pub empty: bool,
    pub model: Option<ModelDetail>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelDetail {
    pub model: String,
    pub description: String,
    pub stats: Vec<(&'static str, String)>,
    pub chart: Chart,
    pub shares: Vec<ShareBar>,
    pub footer: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LimitAccountView {
    pub provider: Option<UsageProviderKind>,
    pub title: String,
    /// The signed-in identity and the machines it is signed in on.
    pub subtitle: String,
    pub checked_at: Option<DateTime<Utc>>,
    pub windows: Vec<LimitWindow>,
    pub notice: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LimitsView {
    pub accounts: Vec<LimitAccountView>,
    pub empty: Option<&'static str>,
}

// --- State --------------------------------------------------------------------------------------

#[derive(Default)]
pub struct UsagePage {
    prefs: UsagePagePreferences,
    excluded: BTreeSet<EnvironmentId>,
    breakdown: Breakdown,
    /// The window the readings answer.
    window: Option<UsageSummaryInput>,
    readings: BTreeMap<EnvironmentId, Reading>,
    /// The last answered window, shown dimmed while another is read.
    previous: Option<(
        UsageSummaryInput,
        BTreeMap<EnvironmentId, Arc<UsageSummary>>,
    )>,
    /// The environments already asked for what is showing.
    asked: BTreeSet<EnvironmentId>,
    refreshing_limits: BTreeSet<EnvironmentId>,
    model: Option<(UsageProviderKind, String)>,
}

impl UsagePage {
    pub fn preferences(&self) -> &UsagePagePreferences {
        &self.prefs
    }

    pub fn restore(&mut self, prefs: UsagePagePreferences) {
        self.prefs = prefs;
    }

    /// The page came into view.
    pub fn show(
        &mut self,
        environments: &[PageEnvironment],
        now: DateTime<Utc>,
        time_zone: &str,
    ) -> Option<Command> {
        self.asked.clear();
        if self.prefs.metric != UsageMetric::Limits {
            self.set_window(window(self.prefs.period, now, time_zone));
        }
        self.ask(environments)
    }

    /// What is still to be asked, for the environments connected now.
    pub fn ask(&mut self, environments: &[PageEnvironment]) -> Option<Command> {
        let connected = |e: &&PageEnvironment| e.connection == ConnectionState::Connected;
        // One that dropped is asked again when it returns.
        for environment in environments.iter().filter(|e| !connected(e)) {
            self.asked.remove(&environment.id);
        }
        let ids: Vec<EnvironmentId> = environments
            .iter()
            .filter(connected)
            .filter(|e| !self.excluded.contains(&e.id) && !self.asked.contains(&e.id))
            .map(|e| e.id.clone())
            .collect();
        if ids.is_empty() {
            return None;
        }
        let command = match self.prefs.metric {
            UsageMetric::Limits => Command::RefreshLimits {
                environment_ids: ids.clone(),
                automatic: true,
            },
            _ => Command::ReadUsage {
                environment_ids: ids.clone(),
                window: self.window.clone()?,
                refresh: false,
            },
        };
        self.asked.extend(ids);
        Some(command)
    }

    pub fn set_metric(
        &mut self,
        metric: UsageMetric,
        environments: &[PageEnvironment],
        now: DateTime<Utc>,
        time_zone: &str,
    ) -> Option<Command> {
        if self.prefs.metric == metric {
            return None;
        }
        let cost_and_tokens =
            self.prefs.metric != UsageMetric::Limits && metric != UsageMetric::Limits;
        self.prefs.metric = metric;
        self.model = None;
        // Cost and Tokens are two views of one reading.
        if cost_and_tokens {
            return None;
        }
        self.show(environments, now, time_zone)
    }

    pub fn set_period(
        &mut self,
        period: Period,
        environments: &[PageEnvironment],
        now: DateTime<Utc>,
        time_zone: &str,
    ) -> Option<Command> {
        if self.prefs.period == period {
            return None;
        }
        self.prefs.period = period;
        self.model = None;
        self.show(environments, now, time_zone)
    }

    /// The Refresh button.
    pub fn refresh(
        &mut self,
        environments: &[PageEnvironment],
        now: DateTime<Utc>,
        time_zone: &str,
    ) -> Option<Command> {
        let ids: Vec<EnvironmentId> = environments
            .iter()
            .filter(|e| {
                e.connection == ConnectionState::Connected && !self.excluded.contains(&e.id)
            })
            .map(|e| e.id.clone())
            .collect();
        if ids.is_empty() {
            return None;
        }
        if self.prefs.metric == UsageMetric::Limits {
            self.refreshing_limits.extend(ids.iter().cloned());
            return Some(Command::RefreshLimits {
                environment_ids: ids,
                automatic: false,
            });
        }
        let next = window(self.prefs.period, now, time_zone);
        self.set_window(next.clone());
        self.asked.extend(ids.iter().cloned());
        Some(Command::ReadUsage {
            environment_ids: ids,
            window: next,
            refresh: true,
        })
    }

    pub fn toggle_environment(
        &mut self,
        id: &EnvironmentId,
        environments: &[PageEnvironment],
    ) -> Option<Command> {
        if !self.excluded.remove(id) {
            self.excluded.insert(id.clone());
        }
        self.ask(environments)
    }

    pub fn toggle_provider(&mut self, provider: UsageProviderKind) {
        if !self.prefs.hidden_providers.remove(&provider) {
            self.prefs.hidden_providers.insert(provider);
        }
        self.model = None;
    }

    pub fn set_breakdown(&mut self, breakdown: Breakdown) {
        self.breakdown = breakdown;
    }

    pub fn open_model(&mut self, provider: UsageProviderKind, model: String) {
        self.model = Some((provider, model));
    }

    /// Whether there was a model's detail to close.
    pub fn close_model(&mut self) -> bool {
        self.model.take().is_some()
    }

    pub fn model_open(&self) -> bool {
        self.model.is_some()
    }

    /// An environment's read of a window moved on.
    pub fn apply_reading(
        &mut self,
        environment: EnvironmentId,
        window: &UsageSummaryInput,
        reading: Reading,
    ) {
        if self.window.as_ref() != Some(window) {
            return;
        }
        self.readings.insert(environment, reading);
    }

    /// An environment's limits read ended. The button waits for its own, not an automatic one.
    pub fn limits_read(&mut self, environment: &EnvironmentId, automatic: bool) {
        if !automatic {
            self.refreshing_limits.remove(environment);
        }
    }

    fn set_window(&mut self, next: UsageSummaryInput) {
        if self.window.as_ref() == Some(&next) {
            return;
        }
        self.asked.clear();
        let answered: BTreeMap<EnvironmentId, Arc<UsageSummary>> =
            std::mem::take(&mut self.readings)
                .into_iter()
                .filter_map(|(id, reading)| Some((id, reading.summary?)))
                .collect();
        if let (Some(window), false) = (self.window.replace(next), answered.is_empty()) {
            self.previous = Some((window, answered));
        }
    }

    // --- Deriving the view ----------------------------------------------------------------------

    pub fn view(&self, environments: &[PageEnvironment]) -> UsageView {
        let selected: Vec<&PageEnvironment> = environments
            .iter()
            .filter(|e| !self.excluded.contains(&e.id))
            .collect();
        let limits = self.prefs.metric == UsageMetric::Limits;
        let environments_label = if selected.len() == environments.len() {
            "All environments".into()
        } else if let [only] = selected.as_slice() {
            only.label.clone()
        } else {
            format!("{} environments", selected.len())
        };
        let noun = if limits { "limits" } else { "usage" };
        let body = if environments.is_empty() {
            Body::Message(vec![format!("Connect an environment to see {noun}.")])
        } else if selected.is_empty() {
            Body::Message(vec![format!("Select an environment to see {noun}.")])
        } else if limits {
            Body::Limits(self.limits(&selected))
        } else {
            self.overview(&selected)
        };
        let refreshing = if limits {
            selected
                .iter()
                .any(|e| self.refreshing_limits.contains(&e.id))
        } else {
            selected
                .iter()
                .any(|e| self.readings.get(&e.id).is_some_and(|r| r.pending))
        };
        let access = if limits {
            Vec::new()
        } else {
            self.access_lines(&selected)
        };
        UsageView {
            metric: self.prefs.metric,
            period: self.prefs.period,
            environments_label,
            environments: environments
                .iter()
                .map(|e| EnvironmentOption {
                    id: e.id.clone(),
                    label: e.label.clone(),
                    selected: !self.excluded.contains(&e.id),
                    status: self.status(e),
                })
                .collect(),
            providers: self.provider_options(&selected),
            date_range: self.window.as_ref().filter(|_| !limits).map(date_range),
            refreshing,
            access,
            body,
        }
    }

    fn status(&self, environment: &PageEnvironment) -> String {
        match environment.connection {
            ConnectionState::Connected => {}
            ConnectionState::Connecting => return "Connecting…".into(),
            _ => return "Unavailable".into(),
        }
        if self.prefs.metric == UsageMetric::Limits {
            return if self.refreshing_limits.contains(&environment.id) {
                "Refreshing…".into()
            } else {
                "Ready".into()
            };
        }
        let Some(reading) = self.readings.get(&environment.id) else {
            return "Scanning…".into();
        };
        if let Some(summary) = &reading.summary {
            let mismatch = merge_usage(&[EnvironmentUsage {
                environment_id: environment.id.as_str(),
                label: &environment.label,
                summary,
            }])
            .contract_mismatches;
            if !mismatch.is_empty() {
                return "Update required".into();
            }
        }
        if reading.pending {
            let updating = reading.summary.as_ref().and_then(|s| {
                s.sources
                    .iter()
                    .find(|source| source.refreshing == Some(true))
                    .map(|source| source.fingerprint.provider)
            });
            return match updating {
                Some(provider) => format!("Updating {}…", provider_label(provider)),
                None if reading.summary.is_some() => "Refreshing…".into(),
                None => "Scanning…".into(),
            };
        }
        if reading.failure.is_some() {
            return "Unavailable".into();
        }
        "Ready".into()
    }

    fn provider_options(&self, selected: &[&PageEnvironment]) -> Vec<ProviderOption> {
        let mut present: BTreeSet<UsageProviderKind> = self.prefs.hidden_providers.clone();
        if self.prefs.metric == UsageMetric::Limits {
            present.extend(
                selected
                    .iter()
                    .flat_map(|e| &e.providers)
                    .filter(|p| p.account.listed && p.usage_limits.is_some())
                    .filter_map(|p| provider_of_driver(&p.driver)),
            );
        } else {
            for environment in selected {
                if let Some(summary) = self
                    .readings
                    .get(&environment.id)
                    .and_then(|r| r.summary.as_ref())
                {
                    present.extend(summary.buckets.iter().map(|b| b.provider));
                }
            }
        }
        PROVIDERS
            .into_iter()
            .filter(|p| present.contains(p))
            .map(|provider| ProviderOption {
                provider,
                selected: !self.prefs.hidden_providers.contains(&provider),
            })
            .collect()
    }

    fn access_lines(&self, selected: &[&PageEnvironment]) -> Vec<String> {
        let mut lines = Vec::new();
        for environment in selected {
            let Some(summary) = self
                .readings
                .get(&environment.id)
                .and_then(|r| r.summary.as_ref())
            else {
                continue;
            };
            for request in &summary.access_requests {
                let line = format!(
                    "{}: allow usage access for {} in T3 Code to include its usage.",
                    environment.label,
                    provider_label(request.provider)
                );
                if !self.prefs.hidden_providers.contains(&request.provider)
                    && !lines.contains(&line)
                {
                    lines.push(line);
                }
            }
        }
        lines
    }

    /// `summary` without the hidden providers.
    fn shown<'a>(&self, summary: &'a UsageSummary) -> Cow<'a, UsageSummary> {
        let hidden = &self.prefs.hidden_providers;
        if hidden.is_empty() {
            return Cow::Borrowed(summary);
        }
        let mut summary = summary.clone();
        summary.buckets.retain(|b| !hidden.contains(&b.provider));
        summary
            .sources
            .retain(|s| !hidden.contains(&s.fingerprint.provider));
        Cow::Owned(summary)
    }

    fn overview(&self, selected: &[&PageEnvironment]) -> Body {
        let mut answered: Vec<(&PageEnvironment, Cow<UsageSummary>)> = Vec::new();
        let mut failures: Vec<(&str, &str)> = Vec::new();
        // How many are still to give their settled figures.
        let mut awaited = 0;
        for &environment in selected {
            let reading = self.readings.get(&environment.id);
            if let Some(summary) = reading.and_then(|r| r.summary.as_ref()) {
                answered.push((environment, self.shown(summary)));
            }
            let failure = reading.and_then(|r| r.failure);
            if let Some(failure) = failure {
                failures.push((&environment.label, failure.message()));
                continue;
            }
            let unsettled = |r: &Reading| {
                r.summary
                    .as_ref()
                    .is_none_or(|s| s.sources.iter().any(|s| s.refreshing == Some(true)))
            };
            match (environment.connection, reading) {
                (ConnectionState::Connected | ConnectionState::Connecting, None) => awaited += 1,
                (ConnectionState::Connecting, Some(r)) => {
                    awaited += usize::from(unsettled(r));
                }
                (_, Some(r)) => awaited += usize::from(r.pending && unsettled(r)),
                (_, None) => {
                    failures.push((&environment.label, UsageFailure::NotConnected.message()));
                }
            }
        }

        let (window, dimmed) = if answered.is_empty() {
            if awaited == 0 {
                let several = selected.len() > 1;
                return Body::Message(
                    failures
                        .iter()
                        .map(|(label, message)| {
                            if several {
                                format!("{label}: {message}")
                            } else {
                                (*message).to_owned()
                            }
                        })
                        .collect(),
                );
            }
            let Some((window, summaries)) = &self.previous else {
                return Body::Loading;
            };
            answered = selected
                .iter()
                .filter_map(|&e| Some((e, self.shown(summaries.get(&e.id)?))))
                .collect();
            if answered.is_empty() {
                return Body::Loading;
            }
            (window, true)
        } else {
            match &self.window {
                Some(window) => (window, false),
                None => return Body::Loading,
            }
        };

        let inputs: Vec<EnvironmentUsage> = answered
            .iter()
            .map(|(environment, summary)| EnvironmentUsage {
                environment_id: environment.id.as_str(),
                label: &environment.label,
                summary,
            })
            .collect();
        let merged = merge_usage(&inputs);

        let mut notices: Vec<String> = Vec::new();
        if !dimmed {
            notices.extend(failures.iter().map(|(label, m)| format!("{label}: {m}")));
        }
        for (id, mismatch) in &merged.contract_mismatches {
            let label = selected
                .iter()
                .find(|e| e.id.as_str() == id)
                .map_or(id.as_str(), |e| &e.label);
            notices.push(format::contract_mismatch(label, *mismatch));
        }
        notices.extend(format::source_messages(
            answered.iter().flat_map(|(_, s)| &s.sources),
        ));
        if !merged.duplicate_sources.is_empty() {
            notices.push(format!(
                "Counted once across environments sharing a transcript directory: {}",
                merged.duplicate_sources.join(", ")
            ));
        }
        if !dimmed && awaited > 0 {
            notices.push("Totals are partial while selected environments scan.".into());
        }

        let metric = self.prefs.metric;
        let hourly = window.resolution == Some(UsageResolution::Hour);
        let providers = active_providers(&merged);
        let (total, subtitle) = match metric {
            UsageMetric::Tokens => (
                format::tokens(merged.total_tokens as f64),
                format!("{} · tokens", sessions(merged.sessions)),
            ),
            _ => (
                format::usd(merged.cost_usd),
                format!("{} · API estimate", sessions(merged.sessions)),
            ),
        };
        let unpriced = (metric == UsageMetric::Cost && merged.unpriced_share > 0.0).then(|| {
            format!(
                "API estimate excludes {} unpriced records.",
                format::percent(merged.unpriced_share)
            )
        });
        let t = &merged.tokens;
        let totals = vec![
            (
                "Processed tokens",
                format::tokens(merged.total_tokens as f64),
            ),
            ("Cached input", format::tokens(t.cached_input_tokens as f64)),
            (
                "Uncached input",
                format::tokens(t.uncached_input_tokens as f64),
            ),
            ("Output", format::tokens(t.output_tokens as f64)),
            ("Cache savings", format::usd(merged.cache_savings_usd)),
        ];
        let table = match self.breakdown {
            Breakdown::Model => Table::Models(model_rows(&merged, metric)),
            Breakdown::Time => time_table(&merged, window, metric),
        };
        Body::Overview(Box::new(Overview {
            dimmed,
            notices,
            total,
            subtitle,
            unpriced,
            providers: provider_rows(&merged, metric),
            chart: chart(&merged, window, metric, providers),
            totals,
            shares: shares(&merged, metric),
            breakdown: self.breakdown,
            time_heading: if hourly { "Hour" } else { "Day" },
            table,
            empty: merged.records == 0,
            model: self.model_detail(&inputs, &merged, window),
        }))
    }

    fn model_detail(
        &self,
        inputs: &[EnvironmentUsage],
        merged: &MergedUsage,
        window: &UsageSummaryInput,
    ) -> Option<ModelDetail> {
        let (provider, name) = self.model.as_ref()?;
        let model = merged
            .models
            .iter()
            .find(|m| m.provider == *provider && m.model == *name)?;
        let only: Vec<UsageSummary> = inputs
            .iter()
            .map(|input| {
                let mut summary = input.summary.clone();
                summary
                    .buckets
                    .retain(|b| b.provider == *provider && b.model == *name);
                summary
            })
            .collect();
        let only: Vec<EnvironmentUsage> = inputs
            .iter()
            .zip(&only)
            .map(|(input, summary)| EnvironmentUsage {
                environment_id: input.environment_id,
                label: input.label,
                summary,
            })
            .collect();
        let only = merge_usage(&only);

        // A model with no price has no cost to draw.
        let metric = if model.cost_unknown() {
            UsageMetric::Tokens
        } else {
            self.prefs.metric
        };
        let mut description = provider_label(*provider).to_owned();
        let share = match metric {
            UsageMetric::Tokens => format!("{} of tokens", format::percent(model.token_share)),
            _ => format!("{} of cost", format::percent(model.cost_share)),
        };
        description = format!("{description} · {share}");
        let unknown = || "Unpriced".to_owned();
        let stats = vec![
            (
                "Cost",
                if model.cost_unknown() {
                    unknown()
                } else {
                    format::usd(model.cost_usd)
                },
            ),
            ("Tokens", format::tokens(model.total_tokens as f64)),
            (
                "Per 1M tokens",
                model.cost_per_million().map_or_else(unknown, format::usd),
            ),
            (
                "Cache hit",
                model
                    .cache_hit_rate()
                    .map_or_else(|| "-".into(), format::percent),
            ),
        ];
        Some(ModelDetail {
            model: model.model.clone(),
            description,
            stats,
            chart: spelled_out(chart(&only, window, metric, vec![*provider])),
            shares: shares(&only, metric),
            footer: (model.unpriced_tokens > 0.0).then(|| {
                format!(
                    "{} tokens have no known price",
                    format::tokens(model.unpriced_tokens)
                )
            }),
        })
    }

    fn limits(&self, selected: &[&PageEnvironment]) -> LimitsView {
        // The workspaces each login is known by, so a report without one joins the only one.
        let mut workspaces: HashMap<String, BTreeSet<&str>> = HashMap::new();
        for provider in selected.iter().flat_map(|e| &e.providers) {
            if let (true, Some(key), Some(workspace)) = (
                provider.account.enabled,
                login(provider),
                &provider.account.workspace_id,
            ) {
                workspaces.entry(key).or_default().insert(workspace);
            }
        }
        let account_key = |provider: &ProviderInstance| {
            let key = login(provider)?;
            if let Some(workspace) = &provider.account.workspace_id {
                return Some(format!("{key}:{workspace}"));
            }
            match workspaces.get(&key) {
                None => Some(key),
                Some(known) => {
                    let mut known = known.iter();
                    match (known.next(), known.next()) {
                        (Some(only), None) => Some(format!("{key}:{only}")),
                        _ => None,
                    }
                }
            }
        };

        struct Account<'a> {
            key: String,
            provider: &'a ProviderInstance,
            limits: &'a UsageLimits,
            environments: Vec<&'a str>,
        }
        let mut accounts: Vec<Account> = Vec::new();
        for environment in selected {
            for provider in &environment.providers {
                let Some(limits) = provider.usage_limits.as_ref() else {
                    continue;
                };
                let hidden = provider_of_driver(&provider.driver)
                    .is_some_and(|p| self.prefs.hidden_providers.contains(&p));
                if !provider.account.listed || hidden {
                    continue;
                }
                let key = account_key(provider).unwrap_or_else(|| {
                    format!("{}:{}", environment.id.as_str(), provider.instance_id)
                });
                match accounts.iter_mut().find(|a| a.key == key) {
                    Some(account) => {
                        if limits.checked_at > account.limits.checked_at {
                            account.limits = limits;
                            account.provider = provider;
                        }
                        if !account.environments.contains(&environment.label.as_str()) {
                            account.environments.push(&environment.label);
                        }
                    }
                    None => accounts.push(Account {
                        key,
                        provider,
                        limits,
                        environments: vec![&environment.label],
                    }),
                }
            }
        }
        let accounts: Vec<LimitAccountView> = accounts
            .into_iter()
            .map(|account| {
                let environments = account.environments.join(", ");
                let notice = match &account.limits.unavailable {
                    // Kiln cannot grant it; T3 Code can.
                    Some(Unavailable::NeedsUsageAccess) => {
                        Some("Allow usage access in T3 Code to read these limits.".into())
                    }
                    _ => account.limits.notice(),
                };
                LimitAccountView {
                    provider: provider_of_driver(&account.provider.driver),
                    title: account.provider.name.clone(),
                    subtitle: match &account.provider.account.email {
                        Some(email) => format!("{email} · {environments}"),
                        None => environments,
                    },
                    checked_at: account.limits.checked_at,
                    windows: account.limits.windows.clone(),
                    notice,
                }
            })
            .collect();
        LimitsView {
            empty: accounts
                .is_empty()
                .then_some("No provider on the selected environments reports subscription limits."),
            accounts,
        }
    }
}

/// `{driver}:{email}`, else the credential's fingerprint.
fn login(provider: &ProviderInstance) -> Option<String> {
    let account = &provider.account;
    let email = account
        .email
        .as_deref()
        .map(|email| email.trim().to_lowercase())
        .filter(|email| !email.is_empty());
    match email {
        Some(email) => Some(format!("{}:{email}", provider.driver)),
        None => account
            .credential
            .as_ref()
            .map(|c| format!("{}:credential:{c}", provider.driver)),
    }
}

fn date_range(window: &UsageSummaryInput) -> String {
    match (&window.since_time, &window.until_time) {
        (Some(since), Some(until)) => format!(
            "{} to {}",
            format::date_time_short(since, &window.time_zone),
            format::date_time_short(until, &window.time_zone)
        ),
        _ => format!(
            "{} to {}",
            format::day_short(&window.since_day),
            format::day_short(&window.until_day)
        ),
    }
}

fn sessions(count: u64) -> String {
    let noun = if count == 1 { "session" } else { "sessions" };
    format!("{} {noun}", format::count(count))
}

fn amount(metric: UsageMetric, cost: f64, tokens: u64) -> f64 {
    match metric {
        UsageMetric::Tokens => tokens as f64,
        _ => cost,
    }
}

fn amount_text(metric: UsageMetric, value: f64) -> String {
    match metric {
        UsageMetric::Tokens => format::tokens(value),
        _ => format::usd(value),
    }
}

/// Providers with something to show, in presentation order.
fn active_providers(merged: &MergedUsage) -> Vec<UsageProviderKind> {
    PROVIDERS
        .into_iter()
        .filter(|kind| {
            merged
                .providers
                .iter()
                .any(|p| p.provider == *kind && (p.total_tokens > 0 || p.cost_usd > 0.0))
        })
        .collect()
}

fn provider_rows(merged: &MergedUsage, metric: UsageMetric) -> Vec<ProviderRow> {
    let active = active_providers(merged);
    let mut rows: Vec<_> = active
        .iter()
        .filter_map(|kind| merged.providers.iter().find(|p| p.provider == *kind))
        .collect();
    rows.sort_by(|a, b| {
        amount(metric, b.cost_usd, b.total_tokens).total_cmp(&amount(
            metric,
            a.cost_usd,
            a.total_tokens,
        ))
    });
    rows.into_iter()
        .map(|p| ProviderRow {
            provider: p.provider,
            sessions: sessions(p.sessions),
            value: amount_text(metric, amount(metric, p.cost_usd, p.total_tokens)),
            detail: match metric {
                UsageMetric::Tokens => format!(
                    "{} of tokens · {}",
                    format::percent(p.token_share),
                    format::usd(p.cost_usd)
                ),
                _ => format!(
                    "{} of cost · {} tokens",
                    format::percent(p.cost_share),
                    format::tokens(p.total_tokens as f64)
                ),
            },
        })
        .collect()
}

/// A line per provider over every day (or hour) of the window, zero where nothing happened.
fn chart(
    merged: &MergedUsage,
    window: &UsageSummaryInput,
    metric: UsageMetric,
    series: Vec<UsageProviderKind>,
) -> Chart {
    let zone = &window.time_zone;
    let point = |label: String, title: String, period: Option<&PeriodTotals>| {
        let values: Vec<f64> = series
            .iter()
            .map(|kind| {
                period
                    .and_then(|p| p.by_provider.get(kind))
                    .map_or(0.0, |a| amount(metric, a.cost_usd, a.total_tokens))
            })
            .collect();
        ChartPoint {
            label,
            title,
            texts: values.iter().map(|v| amount_text(metric, *v)).collect(),
            total: amount_text(metric, values.iter().sum()),
            values,
        }
    };
    let (points, unit): (Vec<ChartPoint>, &str) = match (&window.since_time, &window.until_time) {
        (Some(since), Some(until)) => {
            let hours = format::enumerate_hour_starts(since, until);
            let points = hours
                .iter()
                .map(|hour| {
                    point(
                        format::hour_short(hour, zone),
                        format::breakdown_hour(hour, &hours, zone),
                        merged
                            .hourly
                            .iter()
                            .find(|p| p.hour_start.as_ref() == Some(hour)),
                    )
                })
                .collect();
            (points, "hour")
        }
        _ => {
            let points = format::enumerate_days(&window.since_day, &window.until_day)
                .iter()
                .map(|day| {
                    point(
                        format::day_short(day),
                        format::day_short(day),
                        merged.daily.iter().find(|p| p.day == *day),
                    )
                })
                .collect();
            (points, "day")
        }
    };
    let what = match metric {
        UsageMetric::Tokens => "Tokens",
        _ => "Cost",
    };
    let peak = points
        .iter()
        .map(|p| (p.values.iter().sum::<f64>(), p))
        .filter(|(total, _)| *total > 0.0)
        .max_by(|a, b| a.0.total_cmp(&b.0));
    let names: Vec<&str> = series.iter().map(|k| provider_label(*k)).collect();
    let summary = match peak {
        Some((_, peak)) => format!(
            "{what} per {unit} for {}. Highest: {} on {}.",
            names.join(", "),
            peak.total,
            peak.title
        ),
        None => format!("{what} per {unit}: no activity."),
    };
    Chart {
        series,
        points,
        summary,
        metric,
    }
}

/// A chart's summary with every active day or hour in it, where no table says them.
fn spelled_out(mut chart: Chart) -> Chart {
    let active: Vec<String> = chart
        .points
        .iter()
        .filter(|p| p.values.iter().any(|v| *v > 0.0))
        .map(|p| format!("{} {}", p.title, p.total))
        .collect();
    if !active.is_empty() {
        chart.summary = format!("{} {}.", chart.summary, active.join(", "));
    }
    chart
}

const TYPE_SHADES: [(&str, f32); 5] = [
    ("Input", 0.6),
    ("Cache read", 0.3),
    ("Cache write", 0.72),
    ("Output", 1.0),
    ("Other", 0.44),
];

fn share_bar(
    title: &'static str,
    parts: &[(&'static str, f32, f64)],
    text: impl Fn(f64) -> String,
    aside: Option<String>,
) -> Option<ShareBar> {
    let total: f64 = parts.iter().map(|p| p.2).sum();
    (total > 0.0).then(|| ShareBar {
        title,
        segments: parts
            .iter()
            .filter(|p| p.2 > 0.0)
            .map(|&(label, shade, value)| Segment {
                label,
                value: text(value),
                percent: format::percent(value / total),
                share: value / total,
                shade,
            })
            .collect(),
        aside,
    })
}

fn shares(merged: &MergedUsage, metric: UsageMetric) -> Vec<ShareBar> {
    let with_shades = |values: [f64; 5]| -> Vec<(&'static str, f32, f64)> {
        TYPE_SHADES
            .iter()
            .zip(values)
            .map(|(&(label, shade), value)| (label, shade, value))
            .collect()
    };
    let mut bars = Vec::new();
    if metric == UsageMetric::Tokens {
        let t: &UsageTokenTotals = &merged.tokens;
        let values = [
            t.uncached_input_tokens as f64,
            t.cached_input_tokens as f64,
            t.cache_creation_tokens as f64,
            t.output_tokens as f64,
            0.0,
        ];
        bars.extend(share_bar(
            "Tokens by type",
            &with_shades(values),
            format::tokens,
            None,
        ));
        return bars;
    }
    let c = &merged.category_cost;
    // Under half a cent is rounding, not a category of its own.
    let other = if c.unsplit >= 0.005 { c.unsplit } else { 0.0 };
    let values = [c.input, c.cache_read, c.cache_write, c.output, other];
    bars.extend(share_bar(
        "Cost by type",
        &with_shades(values),
        format::usd,
        None,
    ));
    let s = &merged.speed_cost;
    if s.fast > 0.0 || s.ultrafast > 0.0 {
        bars.extend(share_bar(
            "Cost by speed",
            &[
                ("Standard", 0.3, s.standard),
                ("Fast", 0.6, s.fast),
                ("Ultrafast", 1.0, s.ultrafast),
            ],
            format::usd,
            Some(format!("Premium {}", format::usd(s.premium))),
        ));
    }
    bars
}

fn model_rows(merged: &MergedUsage, metric: UsageMetric) -> Vec<ModelRow> {
    let mut models: Vec<&ModelTotals> = merged.models.iter().collect();
    if metric == UsageMetric::Tokens {
        models.sort_by_key(|m| std::cmp::Reverse(m.total_tokens));
    }
    let value = |m: &ModelTotals| amount(metric, m.cost_usd, m.total_tokens);
    let peak = models.iter().map(|m| value(m)).fold(0.0, f64::max);
    models
        .into_iter()
        .map(|m| ModelRow {
            provider: m.provider,
            model: m.model.clone(),
            cost: if m.cost_unknown() {
                "Unpriced".into()
            } else {
                format::usd(m.cost_usd)
            },
            share: match metric {
                UsageMetric::Tokens => format::percent(m.token_share),
                _ if m.cost_unknown() => String::new(),
                _ => format::percent(m.cost_share),
            },
            tokens: format::tokens(m.total_tokens as f64),
            bar: if peak > 0.0 { value(m) / peak } else { 0.0 },
        })
        .collect()
}

fn time_table(merged: &MergedUsage, window: &UsageSummaryInput, metric: UsageMetric) -> Table {
    let columns = active_providers(merged);
    let hourly = window.resolution == Some(UsageResolution::Hour);
    let periods = if hourly {
        &merged.hourly
    } else {
        &merged.daily
    };
    let hours = match (&window.since_time, &window.until_time) {
        (Some(since), Some(until)) => format::enumerate_hour_starts(since, until),
        _ => Vec::new(),
    };
    let mut periods: Vec<&PeriodTotals> = periods.iter().collect();
    periods.sort_by(|a, b| (&b.day, &b.hour_start).cmp(&(&a.day, &a.hour_start)));
    Table::Time {
        heading: if hourly { "Hour" } else { "Day" },
        rows: periods
            .into_iter()
            .map(|period| {
                let label = match &period.hour_start {
                    Some(hour) => format::breakdown_hour(hour, &hours, &window.time_zone),
                    None => format::day_short(&period.day),
                };
                let per_provider: Vec<String> = columns
                    .iter()
                    .map(|kind| {
                        let value = period
                            .by_provider
                            .get(kind)
                            .map_or(0.0, |a| amount(metric, a.cost_usd, a.total_tokens));
                        format!("{} {}", provider_label(*kind), amount_text(metric, value))
                    })
                    .collect();
                TimeRow {
                    spoken: format!(
                        "{label}: {}. Total {}, {} tokens",
                        per_provider.join(", "),
                        format::usd(period.cost_usd),
                        format::tokens(period.total_tokens as f64)
                    ),
                    label,
                    costs: columns
                        .iter()
                        .map(|kind| {
                            format::usd(period.by_provider.get(kind).map_or(0.0, |a| a.cost_usd))
                        })
                        .collect(),
                    total: format::usd(period.cost_usd),
                    tokens: format::tokens(period.total_tokens as f64),
                }
            })
            .collect(),
        columns,
    }
}

#[cfg(test)]
mod tests;

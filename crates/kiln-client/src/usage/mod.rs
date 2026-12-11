//! Usage across environments: which window to ask for, reading it from each server, and merging
//! the answers (T3's `usage.ts`, `usageFormat.ts`, `usageMerge.ts`).

pub mod format;
pub mod merge;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Days, Utc};
use chrono_tz::Tz;
use kiln_protocol::auth::{AuthScope, AuthSessionState};
use kiln_protocol::usage::{UsageResolution, UsageSummary, UsageSummaryInput};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::environment::EnvironmentClient;

/// A period to total.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Period {
    Day,
    Week,
    #[default]
    Month,
    Quarter,
}

impl Period {
    pub const ALL: [Period; 4] = [Self::Day, Self::Week, Self::Month, Self::Quarter];

    pub fn days(self) -> u64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
            Self::Quarter => 90,
        }
    }

    pub fn from_days(days: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.days() == days)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Day => "Past 24h",
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::Quarter => "90 days",
        }
    }
}

/// The viewer's IANA zone, `UTC` when unknown.
pub fn local_time_zone() -> String {
    iana_time_zone::get_timezone()
        .ok()
        .filter(|name| name.parse::<Tz>().is_ok())
        .unwrap_or_else(|| "UTC".into())
}

/// The request for `period` as of `now`: whole days in `time_zone`, or for the past 24 hours,
/// hours ending at the last whole minute.
pub fn window(period: Period, now: DateTime<Utc>, time_zone: &str) -> UsageSummaryInput {
    let zone: Tz = time_zone.parse().unwrap_or(chrono_tz::UTC);
    let day = |at: DateTime<Utc>| at.with_timezone(&zone).date_naive();
    let text = |day: chrono::NaiveDate| day.format("%Y-%m-%d").to_string();
    let mut input = UsageSummaryInput {
        since_day: String::new(),
        until_day: text(day(now)),
        time_zone: zone.name().to_owned(),
        resolution: Some(UsageResolution::Day),
        since_time: None,
        until_time: None,
        await_refresh: None,
        provisional: None,
        max_stale_ms: None,
        model_filter: None,
    };
    if period == Period::Day {
        let until = DateTime::from_timestamp(now.timestamp().div_euclid(60) * 60, 0).unwrap_or(now);
        let since = until - chrono::Duration::hours(24);
        input.since_day = text(day(since));
        input.until_day = text(day(until));
        input.resolution = Some(UsageResolution::Hour);
        input.since_time = Some(format::iso(since));
        input.until_time = Some(format::iso(until));
    } else {
        // Calendar arithmetic: subtracting milliseconds miscounts across a clock change.
        input.since_day = text(
            day(now)
                .checked_sub_days(Days::new(period.days() - 1))
                .unwrap_or_else(|| day(now)),
        );
    }
    input
}

/// Why an environment has no figures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageFailure {
    /// The read failed.
    Failed,
    /// This session may not read diagnostics.
    NoAccess,
    /// Whether it may could not be asked.
    AccessUnknown,
    NotConnected,
}

impl UsageFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Failed => "This environment could not report usage.",
            Self::NoAccess => "This connection does not have access to diagnostics and usage.",
            Self::AccessUnknown => {
                "Could not check this connection's access to diagnostics and usage."
            }
            Self::NotConnected => "This environment is not connected.",
        }
    }
}

/// Where one environment's read of a window stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// The latest answer, kept while a newer one is read.
    pub summary: Option<Arc<UsageSummary>>,
    pub pending: bool,
    pub failure: Option<UsageFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadMode {
    /// The page is showing a window: a recent answer will do.
    Open,
    /// The user asked: fetch prices again and rescan.
    Refresh,
}

/// A call that did not answer.
#[derive(Debug)]
pub struct CallFailed {
    pub not_connected: bool,
}

/// What usage reads need of an environment's session.
#[async_trait]
pub trait UsageRpc: Send + Sync {
    /// Whether the session holds `diagnostics:read`.
    async fn diagnostics_access(&self) -> Result<bool, CallFailed>;
    /// The environment's `settings.usageModelFilter`.
    fn model_filter(&self) -> Option<Value>;
    async fn call(&self, method: &str, payload: Value) -> Result<Value, CallFailed>;
}

/// `sessionGrantsScope`: the exact permissions when the server lists them, else the legacy scopes.
pub fn session_grants(session: &AuthSessionState, scope: AuthScope) -> bool {
    if !session.authenticated {
        return false;
    }
    if let Some(permissions) = &session.permissions {
        return permissions.contains(&scope);
    }
    session
        .scopes
        .as_ref()
        .is_some_and(|s| s.contains(&scope) || s.contains(&scope.legacy_parent()))
}

#[async_trait]
impl UsageRpc for EnvironmentClient {
    async fn diagnostics_access(&self) -> Result<bool, CallFailed> {
        let record = self.record();
        let url = format!(
            "{}api/auth/session",
            crate::http::base_url(&record.base_url)
        );
        let failed = |_| CallFailed {
            not_connected: false,
        };
        let response = self
            .http
            .get(url)
            .bearer_auth(&record.token)
            .send()
            .await
            .map_err(failed)?;
        let session: AuthSessionState = response.json().await.map_err(failed)?;
        Ok(session_grants(&session, AuthScope::DiagnosticsRead))
    }

    fn model_filter(&self) -> Option<Value> {
        let config = self.config().read();
        let filter = config.as_ref()?.settings.get("usageModelFilter")?;
        filter.is_object().then(|| filter.clone())
    }

    async fn call(&self, method: &str, payload: Value) -> Result<Value, CallFailed> {
        EnvironmentClient::call(self, method, payload)
            .await
            .map_err(|error| CallFailed {
                not_connected: matches!(error, crate::environment::MutationError::NotConnected),
            })
    }
}

/// How long an answer is shown again without asking.
const REUSE: Duration = Duration::from_secs(2 * 60);
/// How old a server's scan an automatic read accepts.
const MAX_STALE_MS: u64 = 60_000;
/// How often opening Limits re-reads an environment's limits.
const LIMITS_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// An environment and the window asked of it, with its model filter.
type Key = (String, String);

#[derive(Default)]
struct Held {
    answers: HashMap<Key, (Instant, Arc<UsageSummary>)>,
    reading: HashSet<(Key, ReadMode)>,
    /// Environments whose limits must not be re-read before then.
    limits_after: HashMap<String, Instant>,
}

/// The reads of every environment: answers are kept in memory for a short while.
#[derive(Default)]
pub struct UsageStore(Mutex<Held>);

impl UsageStore {
    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0.lock().expect("usage store")
    }

    /// Reads `window` from one environment, publishing each state it passes through. A read
    /// already under way is left to publish, except that Refresh never waits on an automatic one.
    pub async fn read(
        &self,
        environment: &str,
        rpc: &dyn UsageRpc,
        window: &UsageSummaryInput,
        mode: ReadMode,
        publish: impl Fn(Reading) + Send,
    ) {
        let mut input = window.clone();
        input.model_filter = rpc.model_filter();
        let key = (
            environment.to_owned(),
            serde_json::to_string(&input).unwrap_or_default(),
        );
        let (previous, fresh) = {
            let mut held = self.held();
            let answer = held.answers.get(&key);
            let previous = answer.map(|(_, summary)| summary.clone());
            let fresh = answer.is_some_and(|(at, _)| at.elapsed() < REUSE);
            if !(mode == ReadMode::Open && fresh) {
                let refreshing = held.reading.contains(&(key.clone(), ReadMode::Refresh));
                if refreshing || !held.reading.insert((key.clone(), mode)) {
                    return;
                }
            }
            (previous, fresh)
        };
        if mode == ReadMode::Open && fresh {
            publish(Reading {
                summary: previous,
                ..Reading::default()
            });
            return;
        }
        let _reading = Done(self, (key.clone(), mode));
        publish(Reading {
            summary: previous.clone(),
            pending: true,
            failure: None,
        });
        let fail = |failure: UsageFailure| {
            publish(Reading {
                summary: previous.clone(),
                pending: false,
                failure: Some(failure),
            });
        };
        let of = |error: CallFailed, otherwise: UsageFailure| {
            if error.not_connected {
                UsageFailure::NotConnected
            } else {
                otherwise
            }
        };
        match rpc.diagnostics_access().await {
            Ok(true) => {}
            Ok(false) => return fail(UsageFailure::NoAccess),
            Err(error) => return fail(of(error, UsageFailure::AccessUnknown)),
        }
        if mode == ReadMode::Refresh {
            // A failed price refresh still reads.
            let _ = rpc.call("server.refreshUsageRates", json!({})).await;
        }
        match mode {
            ReadMode::Open => {
                input.provisional = previous.is_none().then_some(true);
                input.max_stale_ms = Some(MAX_STALE_MS);
            }
            ReadMode::Refresh => input.await_refresh = Some(true),
        }
        let mut summary = match ask(rpc, &input).await {
            Ok(summary) => summary,
            Err(error) => return fail(of(error, UsageFailure::Failed)),
        };
        if summary.sources.iter().any(|s| s.refreshing == Some(true)) {
            let provisional = Arc::new(summary);
            publish(Reading {
                summary: Some(provisional.clone()),
                pending: true,
                failure: None,
            });
            input.provisional = None;
            input.await_refresh = Some(true);
            summary = match ask(rpc, &input).await {
                Ok(summary) => summary,
                // The figures already shown stay.
                Err(error) => {
                    return publish(Reading {
                        summary: Some(provisional),
                        pending: false,
                        failure: Some(of(error, UsageFailure::Failed)),
                    });
                }
            };
        }
        let summary = Arc::new(summary);
        self.held()
            .answers
            .insert(key, (Instant::now(), summary.clone()));
        publish(Reading {
            summary: Some(summary),
            ..Reading::default()
        });
    }

    /// Re-reads an environment's subscription limits; they arrive on its config stream. Opening
    /// the view (`automatic`) does so at most every five minutes.
    pub async fn refresh_limits(&self, environment: &str, rpc: &dyn UsageRpc, automatic: bool) {
        {
            let mut held = self.held();
            let now = Instant::now();
            if automatic
                && held
                    .limits_after
                    .get(environment)
                    .is_some_and(|at| now < *at)
            {
                return;
            }
            held.limits_after
                .insert(environment.to_owned(), now + LIMITS_INTERVAL);
        }
        let input = json!({"limitsOnly": true, "fresh": !automatic});
        if rpc.call("server.refreshProviders", input).await.is_err() {
            tracing::warn!(environment, "usage limits refresh failed");
        }
    }
}

/// Marks a read finished, however it ends.
struct Done<'a>(&'a UsageStore, (Key, ReadMode));

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.held().reading.remove(&self.1);
    }
}

async fn ask(rpc: &dyn UsageRpc, input: &UsageSummaryInput) -> Result<UsageSummary, CallFailed> {
    let payload = serde_json::to_value(input).unwrap_or(Value::Null);
    let answer = rpc.call("server.getUsageSummary", payload).await?;
    serde_json::from_value(answer).map_err(|error| {
        tracing::warn!(%error, "unreadable usage summary");
        CallFailed {
            not_connected: false,
        }
    })
}

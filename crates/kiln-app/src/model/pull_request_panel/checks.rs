//! Which reading of the checks is newest (T3's `pullRequestChecks.ts`), and what the tab says of
//! them.

use std::time::Duration;

use chrono::{DateTime, Utc};
use kiln_domain::pull_request_watch as watch;
use kiln_protocol::orchestration::PullRequestState as WireState;
use kiln_protocol::pull_request::{PullRequestCheck, PullRequestCheckStatus, PullRequestDetail};

use super::PullRequestReads;
use crate::model::PullRequestState;

/// The newest reading of the checks.
pub(super) struct Latest<'a> {
    pub state: PullRequestState,
    pub checks: &'a [PullRequestCheck],
    pub read_at: DateTime<Utc>,
    pub answer: u64,
    /// They were read by themselves, after the detail.
    pub alone: bool,
}

/// `resolvePullRequestDetailChecks`: the checks read by themselves, unless the detail is newer.
/// The servers' own times decide when both gave one, else whichever answered last.
///
/// Merged is final, so it counts whoever says it: the thread's link can know before a read does.
pub(super) fn latest(reads: &PullRequestReads) -> Option<Latest<'_>> {
    let mut latest = latest_read(reads)?;
    let link = reads.snapshot.as_ref();
    if link.is_some_and(|link| link.state == WireState::Merged) {
        latest.state = PullRequestState::Merged;
    }
    Some(latest)
}

fn latest_read(reads: &PullRequestReads) -> Option<Latest<'_>> {
    let detail = reads.detail.good()?;
    let of_detail = Latest {
        state: state(detail.value.facts.state),
        checks: &detail.value.facts.checks,
        read_at: detail.read_at,
        answer: detail.answer,
        alone: false,
    };
    let Some(good) = reads.checks.good() else {
        return Some(of_detail);
    };
    let Some(checks) = &good.value else {
        return Some(of_detail);
    };
    let newer = match (detail.value.observed_at, checks.observed_at) {
        (Some(detail), Some(checks)) => checks >= detail,
        _ => good.answer >= detail.answer,
    };
    if !newer {
        return Some(of_detail);
    }
    Some(Latest {
        // Merged is final, whatever an older server's checks say.
        state: match of_detail.state {
            PullRequestState::Merged => PullRequestState::Merged,
            _ => state(checks.state),
        },
        checks: &checks.checks,
        read_at: good.read_at,
        answer: good.answer,
        alone: true,
    })
}

/// The number of the checks' answer that shows the detail to be out of date: it is newer and lists
/// other checks, or other results. The checks don't say which commit they are of, so this is the
/// first sign of a new one.
pub(super) fn outdate_detail(reads: &PullRequestReads) -> Option<u64> {
    let latest = latest(reads).filter(|latest| latest.alone)?;
    let detail = reads.detail.good()?;
    (as_a_set(latest.checks) != as_a_set(&detail.value.facts.checks)).then_some(latest.answer)
}

/// What tells one listing of the checks from another, whatever their order.
fn as_a_set(checks: &[PullRequestCheck]) -> Vec<(&str, Option<&str>, PullRequestCheckStatus)> {
    let mut set: Vec<_> = checks
        .iter()
        .map(|check| (check.name.as_str(), check.url.as_deref(), check.status))
        .collect();
    set.sort_unstable();
    set
}

fn state(state: WireState) -> PullRequestState {
    match state {
        WireState::Open => PullRequestState::Open,
        WireState::Closed => PullRequestState::Closed,
        WireState::Merged => PullRequestState::Merged,
    }
}

/// `pullRequestChecksRefreshIntervalMs`: sooner while a result is still to come.
pub(super) fn interval(checks: &[PullRequestCheck]) -> Duration {
    let unsettled = checks.is_empty()
        || checks.iter().any(|check| {
            matches!(
                check.status,
                PullRequestCheckStatus::Pending | PullRequestCheckStatus::ActionRequired
            )
        });
    Duration::from_secs(if unsettled { 45 } else { 60 })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckOutcome {
    Failed,
    Cancelled,
}

impl CheckOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// A check that needs fixing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailingCheck {
    pub name: String,
    pub outcome: CheckOutcome,
    pub description: Option<String>,
    /// Its page: its own link when that is `https`, else the pull request's list of checks.
    pub url: Option<String>,
    /// Its own link, as the host reported it.
    pub(super) reported_url: Option<String>,
}

impl FailingCheck {
    /// The check as a watch describes it.
    pub(super) fn watched(&self) -> watch::Check {
        watch::Check {
            name: self.name.clone(),
            status: match self.outcome {
                CheckOutcome::Failed => watch::CheckStatus::Failure,
                CheckOutcome::Cancelled => watch::CheckStatus::Cancelled,
            },
            url: self.reported_url.clone(),
            required: None,
            placeholder: false,
        }
    }

    /// The item in words, for the accessibility tree.
    pub fn accessible_name(&self) -> String {
        let mut name = format!("Check {}: {}", self.name, self.outcome.label());
        if let Some(description) = &self.description {
            name.push_str(&format!(". {description}"));
        }
        name
    }
}

/// The checks as the tab lists and counts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckSummary {
    pub failing: Vec<FailingCheck>,
    pub running: usize,
    /// Waiting for someone to act, such as a maintainer's approval.
    pub waiting: usize,
    /// The host could not list them all.
    pub partial: bool,
    /// No check has reported yet.
    pub unreported: bool,
}

impl CheckSummary {
    pub(super) fn of(checks: &[PullRequestCheck], detail: &PullRequestDetail) -> Self {
        let mut summary = CheckSummary {
            unreported: checks.is_empty(),
            ..Default::default()
        };
        for check in checks {
            if check.placeholder == Some(true) {
                summary.partial = true;
                continue;
            }
            let outcome = match check.status {
                PullRequestCheckStatus::Failure => CheckOutcome::Failed,
                PullRequestCheckStatus::Cancelled => CheckOutcome::Cancelled,
                PullRequestCheckStatus::Pending => {
                    summary.running += 1;
                    continue;
                }
                PullRequestCheckStatus::ActionRequired => {
                    summary.waiting += 1;
                    continue;
                }
                PullRequestCheckStatus::Success
                | PullRequestCheckStatus::Skipped
                | PullRequestCheckStatus::Neutral => continue,
            };
            summary.failing.push(FailingCheck {
                name: check.name.clone(),
                outcome,
                description: check
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned),
                url: check
                    .url
                    .clone()
                    .filter(|url| is_https(url))
                    .or_else(|| checks_page(detail)),
                reported_url: check.url.clone(),
            });
        }
        summary
    }
}

/// GitHub's page of a pull request's checks.
fn checks_page(detail: &PullRequestDetail) -> Option<String> {
    let url = detail.facts.url.trim_end_matches('/');
    (detail.provider == "github" && is_https(url)).then(|| format!("{url}/checks"))
}

/// Whether a URL from a pull request may be opened: only `https`, whoever wrote it.
pub fn is_https(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| url.scheme() == "https")
}

/// The site a link leads to, as its button names it: "GitHub", or the host of any other. A check
/// can link anywhere. The pull request's own host is GitHub when `detail` says it is.
pub fn site_name(url: &str, detail: Option<&PullRequestDetail>) -> String {
    let host = |url: &str| url::Url::parse(url).ok()?.host_str().map(str::to_owned);
    let Some(site) = host(url) else {
        return "another site".to_owned();
    };
    let company_github = detail
        .filter(|detail| detail.provider == "github")
        .and_then(|detail| host(&detail.facts.url));
    let is_github = site == "github.com"
        || site.ends_with(".github.com")
        || Some(&site) == company_github.as_ref();
    if is_github { "GitHub".to_owned() } else { site }
}

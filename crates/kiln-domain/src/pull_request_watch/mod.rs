//! What a pull request watch reports, and the wakes it sends (`pullRequestWatch.ts`).
//!
//! [`evaluate`] compares one read of the pull request with where the watch left off
//! ([`PullRequestWatch`]) and returns the news and where the watch is now. The messages turn news
//! into the text that wakes the agent. Pure: the reactor in `kiln-server` reads the host and
//! dispatches what these decide. [`Told`] finds the items a wake named.
//!
//! The wake texts are T3's, word for word, "T3 Code" and tool names included: agents and the
//! T3 clients read them.

mod message;
mod tasks;
mod told;

use std::collections::HashSet;

use chrono::{DateTime, SecondsFormat};
use kiln_protocol::orchestration::{AwaitingBaseline, Mergeability, PullRequestWatch};

pub use message::{
    READ_FAILURE_LIMIT, Wake, combine_wakes, end_message, give_up_message, unusable_host_message,
    watch_message,
};
pub use tasks::{WATCH_TASK_PREFIX, with_watch_tasks};
pub use told::Told;

/// Bounds consecutive comment-only wakes to stop bot reply loops; check, conflict, or push news
/// resets it (`PULL_REQUEST_WATCH_WAKE_LIMIT`).
pub const WAKE_LIMIT: u64 = 10;
/// How long a head may go without any check before the agent is told none reported.
pub const NO_CHECKS_MS: i64 = 15 * 60_000;

/// `PullRequestCheck["status"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CheckStatus {
    Pending,
    Success,
    Failure,
    Cancelled,
    Skipped,
    Neutral,
    ActionRequired,
}

impl CheckStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckStatus::Pending => "pending",
            CheckStatus::Success => "success",
            CheckStatus::Failure => "failure",
            CheckStatus::Cancelled => "cancelled",
            CheckStatus::Skipped => "skipped",
            CheckStatus::Neutral => "neutral",
            CheckStatus::ActionRequired => "action-required",
        }
    }
}

/// One check on the pull request's head (`PullRequestCheck`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub url: Option<String>,
    /// Whether branch protection requires it; `None` when the host did not say.
    pub required: Option<bool>,
    /// Stands for a read the host could not finish (workflow approvals).
    pub placeholder: bool,
}

/// A comment or review on the pull request (`PullRequestComment`, the fields the watch reads).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remark {
    pub id: String,
    /// The author's login.
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub url: Option<String>,
    /// The file a review comment is on.
    pub path: Option<String>,
    /// A review's verdict (`APPROVED`, `CHANGES_REQUESTED`, …).
    pub review_state: Option<String>,
}

/// The last time the merge queue let go of the pull request (`PullRequestMergeQueueRemoval`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeQueueRemoval {
    pub id: String,
    pub removed_at: String,
    pub reason: Option<String>,
}

/// One read of an open pull request: what [`evaluate`] needs of `PullRequestDetail`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchRead {
    /// The host always reports checks, so an empty list after a while means none will come
    /// (`capabilities.checksAlwaysReport`).
    pub checks_always_report: bool,
    pub head_sha: Option<String>,
    pub checks: Vec<Check>,
    pub mergeability: Mergeability,
    /// Who the server reads as; their own remarks are never news.
    pub viewer: Option<String>,
    /// The pull request's author, standing in for the viewer when the host did not name one.
    pub author: Option<String>,
    pub rebase_required: Option<bool>,
    pub merge_queue_removal: Option<MergeQueueRemoval>,
}

/// `PullRequestWatchChange`: one piece of news.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    ChecksFailed(Vec<Check>),
    ChecksPassed { count: usize, required: bool },
    ChecksFinished { passed: usize, failing: Vec<Check> },
    ChecksAwaitingApproval(Vec<Check>),
    Remarks(Vec<Remark>),
    NoChecks { minutes: i64 },
    Conflicting,
    NeedsRebase,
    MergeQueueRemoved { reason: Option<String> },
}

impl Change {
    /// T3's `kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Change::ChecksFailed(_) => "checks-failed",
            Change::ChecksPassed { .. } => "checks-passed",
            Change::ChecksFinished { .. } => "checks-finished",
            Change::ChecksAwaitingApproval(_) => "checks-awaiting-approval",
            Change::Remarks(_) => "remarks",
            Change::NoChecks { .. } => "no-checks",
            Change::Conflicting => "conflicting",
            Change::NeedsRebase => "needs-rebase",
            Change::MergeQueueRemoved { .. } => "merge-queue-removed",
        }
    }
}

/// `PullRequestWatchReport`.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub changes: Vec<Change>,
    pub next: PullRequestWatch,
    /// Too many comment-only wakes in a row: the watch ends with this one.
    pub exhausted: bool,
}

fn is_failed(check: &Check) -> bool {
    matches!(check.status, CheckStatus::Failure | CheckStatus::Cancelled)
}

/// A GitHub Actions job's URL extends its workflow run's URL; their names need not match.
fn workflow_run_of(url: Option<&str>) -> Option<String> {
    use std::sync::LazyLock;
    static RUN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^.*/actions/runs/\d+").expect("valid pattern"));
    RUN.find(url?).map(|found| found.as_str().to_owned())
}

fn approval_key(check: &Check) -> String {
    workflow_run_of(check.url.as_deref()).unwrap_or_else(|| check.name.clone())
}

pub fn parse_ms(at: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp_millis())
}

fn iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_review_acknowledgement(remark: &Remark) -> bool {
    use std::sync::LazyLock;
    static ACK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"<!-- This is an auto-generated reply by CodeRabbit -->[\s\S]*?<summary>[^\p{L}<]*Actions? performed</summary>\s*(?:<dl>\s*<dd>\s*<br>\s*)?(?:Full review|Review) triggered\.",
        )
        .expect("valid pattern")
    });
    let Some(login) = &remark.author else {
        return false;
    };
    let login = login.to_lowercase();
    if login.strip_suffix("[bot]").unwrap_or(&login) != "coderabbitai" {
        return false;
    }
    let head: String = remark.body.chars().take(1_000).collect();
    ACK.is_match(&head)
}

fn dedup(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .filter(|name| seen.insert(name.clone()))
        .collect()
}

/// `evaluatePullRequestWatch`: the news in `read` since `watch`, at `now_ms`. `remarks` is `None`
/// when they could not be read completely; the watermark then stays where it was.
pub fn evaluate(
    watch: &PullRequestWatch,
    read: &WatchRead,
    remarks: Option<&[Remark]>,
    now_ms: i64,
) -> Report {
    let mut changes = vec![];
    // A read without a head says nothing about pushes, so it keeps the last known one.
    let head_sha = read.head_sha.clone().or_else(|| watch.head_sha.clone());
    let head_moved = watch.head_sha.is_some() && head_sha != watch.head_sha;
    let checks_baseline = watch.awaiting_baseline.is_some() && !head_moved;
    let seeded_pending = watch.checks_pending == Some(true);

    // Hosts can return no checks on read failure; preserve prior state.
    let fresh_or = |kept: &[String]| if head_moved { vec![] } else { kept.to_vec() };
    let mut failed_checks = fresh_or(&watch.failed_checks);
    let mut passed = !head_moved && watch.passed;
    let mut passed_checks = fresh_or(&watch.passed_checks);
    let mut owed_checks = fresh_or(watch.owed_checks.as_deref().unwrap_or_default());
    let owed_before = owed_checks.clone();
    let mut awaiting_approval = fresh_or(watch.awaiting_approval.as_deref().unwrap_or_default());
    let mut approval_announced = !head_moved && watch.approval_announced.unwrap_or(false);
    // A watch with no answer (saved before the field, or since a push) waits only while the
    // clock below runs.
    let mut checks_pending = !head_moved
        && watch
            .checks_pending
            .unwrap_or(matches!(watch.checks_awaited_since, Some(Some(_))));
    // An unavailable approval read cannot establish success or that no checks exist.
    let unread = read.checks.iter().any(|check| check.placeholder);
    let checks: Vec<&Check> = read.checks.iter().filter(|c| !c.placeholder).collect();
    let failed: Vec<&Check> = checks.iter().copied().filter(|c| is_failed(c)).collect();
    let awaiting: Vec<&Check> = checks
        .iter()
        .copied()
        .filter(|c| c.status == CheckStatus::ActionRequired)
        .collect();
    let failed_before = failed_checks.clone();
    let newly_failed: Vec<&Check> = failed
        .iter()
        .copied()
        .filter(|c| !failed_before.contains(&c.name))
        .collect();
    let owned = |checks: &[&Check]| checks.iter().map(|c| (*c).clone()).collect::<Vec<_>>();
    let names = |checks: &[&Check]| checks.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    let mut told_failed = false;
    if !checks.is_empty() {
        // A run awaiting approval waits on a person, like a review, so only running checks
        // count. An unfinished baseline read keeps the seed below for the next one.
        checks_pending = checks.iter().any(|c| c.status == CheckStatus::Pending)
            || (checks_baseline && unread && seeded_pending);
        // The baseline hides failures from before the watch, but CI running at the start can
        // fail before the first read.
        told_failed = !newly_failed.is_empty() && (!checks_baseline || seeded_pending);
        if told_failed {
            changes.push(Change::ChecksFailed(owned(&newly_failed)));
        }
        if !approval_announced && !awaiting.is_empty() {
            if !checks_baseline {
                changes.push(Change::ChecksAwaitingApproval(owned(&awaiting)));
            }
            approval_announced = true;
        }
        failed_checks = names(&failed);

        // Approval reads can omit gated runs. Keep each hold until its jobs finish.
        let awaiting_now = dedup(awaiting.iter().map(|c| approval_key(c)));
        let name_unfinished = |name: &str| {
            let matching: Vec<&&Check> = checks.iter().filter(|c| c.name == name).collect();
            matching.is_empty()
                || matching
                    .iter()
                    .any(|c| matches!(c.status, CheckStatus::Pending | CheckStatus::ActionRequired))
        };
        // GitHub deduplicates jobs across runs, so a visible pending job may hide one in an
        // awaited run. A pending check without a URL could be such a job; one with another
        // host's URL cannot.
        let jobs_pending = checks.iter().any(|c| {
            c.status == CheckStatus::Pending
                && (c.url.is_none() || workflow_run_of(c.url.as_deref()).is_some())
        });
        let finished: HashSet<Option<String>> = if jobs_pending {
            HashSet::new()
        } else {
            checks
                .iter()
                .filter(|c| !matches!(c.status, CheckStatus::ActionRequired | CheckStatus::Pending))
                .map(|c| workflow_run_of(c.url.as_deref()))
                .collect()
        };
        let kept: Vec<String> = awaiting_approval
            .iter()
            .filter(|key| {
                !awaiting_now.contains(key)
                    && if workflow_run_of(Some(key)).as_deref() == Some(key.as_str()) {
                        !finished.contains(&Some((*key).clone()))
                    } else {
                        name_unfinished(key)
                    }
            })
            .cloned()
            .collect();
        awaiting_approval = awaiting_now.into_iter().chain(kept).collect();
    }
    let required: Vec<&Check> = checks
        .iter()
        .copied()
        .filter(|c| c.required == Some(true))
        .collect();
    let gate: &[&Check] = if required.is_empty() {
        &checks
    } else {
        &required
    };
    let passed_now = awaiting_approval.is_empty()
        && gate
            .iter()
            .all(|c| c.status != CheckStatus::Pending && !is_failed(c));
    if !checks.is_empty() && !(unread && passed_now) {
        let gate_names = names(gate);
        let told = if passed && passed_checks.is_empty() {
            gate_names.clone()
        } else {
            passed_checks.clone()
        };
        // Checks can start and finish between sweeps; a new name in the gate is news.
        let gate_grew = gate_names.iter().any(|name| !told.contains(name));
        // A pass told on this head stays told through reruns until a gate check fails.
        let gate_failed = gate.iter().any(|c| is_failed(c));
        // Other checks still pending when required ones passed are owed one wake when all
        // settle. Only those are owed, so later advisory churn never wakes. One turned required
        // is gate news.
        let owed: Vec<String> = if !gate_failed && !told.is_empty() {
            checks
                .iter()
                .filter(|c| c.required != Some(true) && owed_checks.contains(&c.name))
                .map(|c| c.name.clone())
                .collect()
        } else {
            vec![]
        };
        let settled = failed.is_empty()
            && awaiting_approval.is_empty()
            && checks.iter().all(|c| c.status != CheckStatus::Pending);
        owed_checks = owed.clone();
        if passed_now && (told.is_empty() || gate_grew) {
            // CI running at the start that has since settled green is news. The start rollup can
            // be pending only on optional checks, so a passed gate alone is not.
            if !checks_baseline || (seeded_pending && settled) {
                changes.push(Change::ChecksPassed {
                    count: gate.len(),
                    required: !required.is_empty(),
                });
            }
            owed_checks = if required.is_empty() {
                vec![]
            } else {
                checks
                    .iter()
                    .filter(|c| c.required != Some(true) && c.status == CheckStatus::Pending)
                    .map(|c| c.name.clone())
                    .collect()
            };
        } else if settled && !owed.is_empty() {
            changes.push(Change::ChecksPassed {
                count: checks.len(),
                required: false,
            });
            owed_checks = vec![];
        } else if gate_failed {
            // A failed gate never sends the passed wake. A failure seen while other checks run,
            // or a rerun, owes one wake once all have finished; one first told after the others
            // finished gets it now. When every check failed, the failed wake lists all of CI.
            let rerun = failed_before
                .iter()
                .any(|name| !failed_checks.contains(name));
            let running = unread
                || !awaiting_approval.is_empty()
                || checks.iter().any(|c| {
                    matches!(c.status, CheckStatus::Pending | CheckStatus::ActionRequired)
                });
            if running {
                if !owed_before.is_empty() || rerun || !newly_failed.is_empty() {
                    owed_checks = failed_checks.clone();
                }
            } else if !owed_before.is_empty()
                || rerun
                || (told_failed && failed.len() < checks.len())
            {
                changes.push(Change::ChecksFinished {
                    passed: checks
                        .iter()
                        .filter(|c| c.status == CheckStatus::Success)
                        .count(),
                    failing: owned(&failed),
                });
            }
        }
        passed = passed_now;
        // Without required checks, told names add up, so a varying check list cannot wake twice.
        passed_checks = if gate_failed {
            vec![]
        } else if !passed_now {
            told
        } else if !required.is_empty() {
            gate_names
        } else {
            dedup(told.into_iter().chain(gate_names))
        };
    }

    // Only a head never read with checks waits for them. CI can register late on any host, so
    // every host waits, but running out of time is news only where a host always reports
    // checks: elsewhere an empty list can mean there are none.
    let awaited_before = if head_moved || watch.awaiting_baseline == Some(AwaitingBaseline::All) {
        Some(iso(now_ms))
    } else {
        watch.checks_awaited_since.clone().flatten()
    };
    let mut checks_awaited_since = if checks.is_empty() {
        awaited_before
    } else {
        None
    };
    let awaited_ms = checks_awaited_since
        .as_deref()
        .and_then(parse_ms)
        .map_or(0, |since| now_ms - since);
    if !unread && awaited_ms >= NO_CHECKS_MS {
        if read.checks_always_report {
            changes.push(Change::NoChecks {
                minutes: (awaited_ms as f64 / 60_000.0).round() as i64,
            });
        }
        checks_awaited_since = None;
        checks_pending = false;
    } else if checks_awaited_since.is_some() {
        checks_pending = true;
    }

    let own = read
        .viewer
        .as_ref()
        .or(read.author.as_ref())
        .map(|login| login.to_lowercase());
    let through = parse_ms(&watch.remarks_through).unwrap_or(0);
    let active_at = |remark: &Remark| -> String {
        remark
            .edited_at
            .clone()
            .unwrap_or_else(|| remark.created_at.clone())
    };
    let at_ms = |remark: &Remark| parse_ms(&active_at(remark)).unwrap_or(0);
    // Hosts can stamp remarks to the second, so remarks at the boundary time are told apart by ID.
    let fresh: Vec<&Remark> = remarks
        .unwrap_or_default()
        .iter()
        .filter(|remark| {
            let at = at_ms(remark);
            (at > through || (at == through && !watch.remark_ids.contains(&remark.id)))
                && remark.author.as_ref().map(|login| login.to_lowercase()) != own
        })
        .collect();
    let actionable: Vec<Remark> = fresh
        .iter()
        .filter(|remark| !is_review_acknowledgement(remark))
        .map(|remark| (*remark).clone())
        .collect();
    if !actionable.is_empty() {
        changes.push(Change::Remarks(actionable));
    }
    let latest = fresh
        .iter()
        .map(|remark| at_ms(remark))
        .fold(through, i64::max);
    let at_latest: Vec<&&Remark> = fresh.iter().filter(|r| at_ms(r) == latest).collect();
    let (remarks_through, mut remark_ids) = if latest == through {
        (watch.remarks_through.clone(), watch.remark_ids.clone())
    } else {
        (active_at(at_latest[0]), vec![])
    };
    remark_ids.extend(at_latest.iter().map(|remark| remark.id.clone()));

    // Like a failed check, a conflict or rebase a push did not resolve is news for the new head.
    let told_conflict = !head_moved && watch.conflicting;
    let after_baseline = watch.awaiting_baseline != Some(AwaitingBaseline::All);
    if after_baseline && read.mergeability == Mergeability::Conflicting && !told_conflict {
        changes.push(Change::Conflicting);
    }
    let told_rebase = !head_moved && watch.rebase_required == Some(true);
    if after_baseline && read.rebase_required == Some(true) && !told_rebase {
        changes.push(Change::NeedsRebase);
    }
    let rebase_required = read.rebase_required.or(watch.rebase_required);
    // "unknown" is a host still computing after a push; only a clean answer clears a conflict.
    let conflicting = match read.mergeability {
        Mergeability::Unknown => told_conflict,
        mergeability => mergeability == Mergeability::Conflicting,
    };

    // The queue's checks run on a commit of its own, so its head can stay green after the queue
    // drops it. After the first read, IDs avoid comparing the server clock with the host clock.
    // The initial read uses whole seconds to exclude historical removals.
    if let Some(removal) = &read.merge_queue_removal {
        let started_second = parse_ms(&watch.started_at).unwrap_or(0).div_euclid(1000) * 1000;
        // Merging also records a removal, up to a second before the pull request reads as merged.
        if removal.reason.as_deref() != Some("merged")
            && watch
                .merge_queue_removal_id
                .as_ref()
                .and_then(|id| id.as_ref())
                != Some(&removal.id)
            && (watch.merge_queue_removal_id.is_some()
                || parse_ms(&removal.removed_at).is_some_and(|at| at >= started_second))
        {
            changes.push(Change::MergeQueueRemoved {
                reason: removal.reason.clone(),
            });
        }
    }
    // Null records an empty baseline; historical IDs are saved without waking the watch.
    let merge_queue_removal_id = read
        .merge_queue_removal
        .as_ref()
        .map(|removal| removal.id.clone())
        .or_else(|| watch.merge_queue_removal_id.clone().flatten());

    let comments_only =
        !changes.is_empty() && changes.iter().all(|c| matches!(c, Change::Remarks(_)));
    let progress = head_moved || (!changes.is_empty() && !comments_only);
    let wakes = if progress { 0 } else { watch.wakes } + u64::from(comments_only);
    // Only a read that cannot be trusted to show the checks leaves the baseline to the next one.
    let awaiting_baseline = (checks_baseline
        && (unread || (read.head_sha.is_none() && checks.is_empty())))
    .then_some(AwaitingBaseline::Checks);
    Report {
        exhausted: comments_only && wakes >= WAKE_LIMIT,
        changes,
        next: PullRequestWatch {
            started_at: watch.started_at.clone(),
            head_sha,
            failed_checks,
            passed,
            passed_checks,
            owed_checks: Some(owed_checks),
            awaiting_approval: Some(awaiting_approval),
            approval_announced: Some(approval_announced),
            remarks_through,
            remark_ids,
            conflicting,
            rebase_required,
            merge_queue_removal_id: Some(merge_queue_removal_id),
            wakes,
            awaiting_baseline,
            checks_awaited_since: Some(checks_awaited_since),
            checks_pending: Some(checks_pending),
            until: watch.until,
        },
    }
}

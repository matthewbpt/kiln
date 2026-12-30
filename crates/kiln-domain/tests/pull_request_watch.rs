//! The pure watch rules, ported case for case from T3's `pullRequestWatch.test.ts` (afdba59e).

use kiln_domain::pull_request_watch::{
    Change, Check, CheckStatus, MergeQueueRemoval, Remark, Told, WAKE_LIMIT, Wake, WatchRead,
    combine_wakes, end_message, evaluate, watch_message,
};
use kiln_protocol::orchestration::{
    AwaitingBaseline, Mergeability, NotificationOutcome, PullRequestWatch,
};
use serde_json::json;

const STARTED: &str = "2026-10-02T12:00:00.000Z";

fn watch() -> PullRequestWatch {
    PullRequestWatch {
        started_at: STARTED.into(),
        head_sha: None,
        failed_checks: vec![],
        passed: false,
        passed_checks: vec![],
        owed_checks: None,
        awaiting_approval: None,
        approval_announced: None,
        remarks_through: STARTED.into(),
        remark_ids: vec![],
        conflicting: false,
        rebase_required: None,
        merge_queue_removal_id: None,
        wakes: 0,
        awaiting_baseline: None,
        checks_awaited_since: None,
        checks_pending: None,
        until: None,
    }
}

fn baseline(kind: AwaitingBaseline) -> PullRequestWatch {
    PullRequestWatch {
        awaiting_baseline: Some(kind),
        ..watch()
    }
}

fn run(id: u64) -> String {
    format!("https://github.com/o/r/actions/runs/{id}")
}

fn check(name: &str, status: CheckStatus) -> Check {
    Check {
        name: name.into(),
        status,
        url: Some(format!("https://ci.example/{name}")),
        required: None,
        placeholder: false,
    }
}

fn required(name: &str, status: CheckStatus) -> Check {
    Check {
        required: Some(true),
        ..check(name, status)
    }
}

use CheckStatus::{ActionRequired, Cancelled, Failure, Pending, Skipped, Success};

fn detail() -> WatchRead {
    WatchRead {
        checks_always_report: true,
        head_sha: Some("aaaaaaaaaa".into()),
        checks: vec![check("lint", Success), check("test", Pending)],
        mergeability: Mergeability::Mergeable,
        viewer: Some("agent-user".into()),
        author: Some("agent-user".into()),
        rebase_required: None,
        merge_queue_removal: None,
    }
}

fn with_checks(checks: Vec<Check>) -> WatchRead {
    WatchRead { checks, ..detail() }
}

fn remark(login: &str, created_at: &str, body: &str) -> Remark {
    Remark {
        id: format!("{login}-{created_at}"),
        author: Some(login.into()),
        body: body.into(),
        created_at: created_at.into(),
        edited_at: None,
        url: Some(format!("https://github.com/o/r/pull/1#{login}")),
        path: Some("src/index.ts".into()),
        review_state: None,
    }
}

/// The cases read the head once or at one moment, so the no-checks notice never comes due.
fn eval(
    watch: &PullRequestWatch,
    read: &WatchRead,
    remarks: &[Remark],
) -> kiln_domain::pull_request_watch::Report {
    evaluate(watch, read, Some(remarks), 0)
}

fn kinds(changes: &[Change]) -> Vec<&'static str> {
    changes.iter().map(Change::kind).collect()
}

fn message(report: &kiln_domain::pull_request_watch::Report, head: Option<&str>) -> Wake {
    watch_message(1, "https://github.com/o/r/pull/1", "main", head, report)
}

fn code_rabbit_reply(status: &str, action: &str) -> String {
    format!(
        "<!-- coderabbit-ai-generated:v1 -->\n\n<!-- This is an auto-generated reply by CodeRabbit -->\n<!-- CodeRabbit review command invocation: test -->\n<details>\n<summary>{action}</summary>\n<dl>\n<dd>\n<br>\n\n{status}\n\n> Note: CodeRabbit is an incremental review system and does not re-review already reviewed commits.\n\n</dd>\n</dl>\n</details>"
    )
}

#[test]
fn reports_a_required_rebase_once_with_pending_ci() {
    let blocked = WatchRead {
        mergeability: Mergeability::Unknown,
        rebase_required: Some(true),
        ..with_checks(vec![check("test", Pending)])
    };
    let first = eval(&watch(), &blocked, &[]);
    assert!(kinds(&first.changes).contains(&"needs-rebase"));
    assert_eq!(eval(&first.next, &blocked, &[]).changes, vec![]);
    let unknown = eval(
        &first.next,
        &WatchRead {
            rebase_required: None,
            ..blocked.clone()
        },
        &[],
    );
    assert_eq!(eval(&unknown.next, &blocked, &[]).changes, vec![]);
    let clean = eval(
        &first.next,
        &WatchRead {
            rebase_required: Some(false),
            ..blocked.clone()
        },
        &[],
    );
    assert_eq!(
        eval(&clean.next, &blocked, &[]).changes,
        vec![Change::NeedsRebase]
    );
    let pushed = eval(
        &first.next,
        &WatchRead {
            head_sha: Some("bbbbbbbbbb".into()),
            ..blocked.clone()
        },
        &[],
    );
    assert!(kinds(&pushed.changes).contains(&"needs-rebase"));
}

#[test]
fn baselines_already_passed_checks() {
    let green = with_checks(vec![Check {
        required: Some(false),
        ..check("test", Success)
    }]);
    let base = eval(&baseline(AwaitingBaseline::All), &green, &[]);
    assert_eq!(base.changes, vec![]);
    assert_eq!(base.next.head_sha, green.head_sha);
    assert!(base.next.passed);
    assert_eq!(base.next.passed_checks, vec!["test".to_owned()]);
    assert!(!base.exhausted);
    assert_eq!(eval(&base.next, &green, &[]).changes, vec![]);

    let pending = eval(
        &base.next,
        &with_checks(vec![Check {
            required: Some(false),
            ..check("test", Pending)
        }]),
        &[],
    );
    assert_eq!(pending.changes, vec![]);
    let failed = eval(
        &pending.next,
        &with_checks(vec![Check {
            required: Some(false),
            ..check("test", Failure)
        }]),
        &[],
    );
    assert_eq!(failed.changes[0].kind(), "checks-failed");
    let passed = eval(&failed.next, &green, &[]);
    assert_eq!(
        passed.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: false
        }]
    );
    let pushed = WatchRead {
        head_sha: Some("bbbbbbbbbb".into()),
        ..green.clone()
    };
    assert_eq!(
        eval(&passed.next, &pushed, &[]).changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: false
        }]
    );
}

#[test]
fn reports_ci_that_passes_during_registration_once() {
    let green = with_checks(vec![Check {
        required: Some(false),
        ..check("test", Success)
    }]);
    for kind in [AwaitingBaseline::All, AwaitingBaseline::Checks] {
        let start = PullRequestWatch {
            checks_pending: Some(true),
            ..baseline(kind)
        };
        let first = eval(&start, &green, &[]);
        assert_eq!(
            first.changes,
            vec![Change::ChecksPassed {
                count: 1,
                required: false
            }]
        );
        assert_eq!(first.next.checks_pending, Some(false));
        assert_eq!(eval(&first.next, &green, &[]).changes, vec![]);
    }
}

#[test]
fn baselines_existing_failures_and_conflicts_then_reports_new_ones() {
    let broken = WatchRead {
        mergeability: Mergeability::Conflicting,
        rebase_required: Some(true),
        ..with_checks(vec![check("lint", Failure), check("test", Pending)])
    };
    let base = eval(&baseline(AwaitingBaseline::All), &broken, &[]);
    assert_eq!(base.changes, vec![]);
    assert_eq!(base.next.failed_checks, vec!["lint".to_owned()]);
    assert!(!base.next.passed);
    assert!(base.next.conflicting);
    assert_eq!(base.next.rebase_required, Some(true));
    assert_eq!(eval(&base.next, &broken, &[]).changes, vec![]);

    let failed = eval(
        &base.next,
        &WatchRead {
            checks: vec![check("lint", Failure), check("test", Failure)],
            ..broken.clone()
        },
        &[],
    );
    assert_eq!(
        failed.changes,
        vec![
            Change::ChecksFailed(vec![check("test", Failure)]),
            Change::ChecksFinished {
                passed: 0,
                failing: vec![check("lint", Failure), check("test", Failure)],
            },
        ]
    );
    let clean = eval(
        &failed.next,
        &WatchRead {
            rebase_required: Some(false),
            ..detail()
        },
        &[],
    );
    assert_eq!(clean.changes, vec![]);
    assert_eq!(
        eval(&clean.next, &broken, &[]).changes,
        vec![
            Change::ChecksFailed(vec![check("lint", Failure)]),
            Change::Conflicting,
            Change::NeedsRebase,
        ]
    );
}

#[test]
fn reports_failures_on_the_first_read_only_when_ci_was_pending_at_the_start() {
    let red = with_checks(vec![check("lint", Failure), check("test", Pending)]);
    let start = PullRequestWatch {
        checks_pending: Some(true),
        ..baseline(AwaitingBaseline::All)
    };
    let pending = eval(&start, &red, &[]);
    assert_eq!(
        pending.changes,
        vec![Change::ChecksFailed(vec![check("lint", Failure)])]
    );
    assert_eq!(
        eval(
            &pending.next,
            &with_checks(vec![check("lint", Failure), check("test", Success)]),
            &[]
        )
        .changes,
        vec![Change::ChecksFinished {
            passed: 1,
            failing: vec![check("lint", Failure)]
        }]
    );
    let quiet = PullRequestWatch {
        checks_pending: Some(false),
        ..baseline(AwaitingBaseline::All)
    };
    assert_eq!(eval(&quiet, &red, &[]).changes, vec![]);

    // A read the host could not finish keeps the baseline and must keep the seed with it.
    let placeholder = Check {
        placeholder: true,
        ..check("Workflow approval status", Pending)
    };
    let incomplete = eval(
        &start,
        &with_checks(vec![check("lint", Success), placeholder]),
        &[],
    );
    assert_eq!(incomplete.changes, vec![]);
    assert_eq!(
        eval(
            &incomplete.next,
            &with_checks(vec![check("lint", Success), check("gated", Failure)]),
            &[]
        )
        .changes,
        vec![
            Change::ChecksFailed(vec![check("gated", Failure)]),
            Change::ChecksFinished {
                passed: 1,
                failing: vec![check("gated", Failure)]
            },
        ]
    );
}

#[test]
fn reports_remarks_after_the_watch_started_while_baselining_checks_and_conflicts() {
    let green = WatchRead {
        mergeability: Mergeability::Conflicting,
        ..with_checks(vec![check("test", Success)])
    };
    let comments = vec![
        remark("reviewer", "2026-10-02T11:00:00Z", "Please rename this."),
        remark("reviewer", "2026-10-02T12:06:00Z", "Please rename this."),
    ];
    let base = eval(&baseline(AwaitingBaseline::All), &green, &comments);
    assert_eq!(
        base.changes,
        vec![Change::Remarks(vec![comments[1].clone()])]
    );
    assert!(base.next.passed);
    assert!(base.next.conflicting);
    assert_eq!(base.next.wakes, 1);
    assert_eq!(eval(&base.next, &green, &comments).changes, vec![]);
}

#[test]
fn reports_success_on_checks_that_appear_after_a_first_read_without_any() {
    let empty = eval(&baseline(AwaitingBaseline::All), &with_checks(vec![]), &[]);
    assert_eq!(empty.changes, vec![]);
    assert_eq!(empty.next.awaiting_baseline, None);
    assert_eq!(empty.next.checks_pending, Some(true));
    assert_eq!(
        eval(&empty.next, &with_checks(vec![check("test", Success)]), &[]).changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: false
        }]
    );
}

#[test]
fn reports_pending_advisory_checks_finishing_after_a_required_check_baseline() {
    let initial = with_checks(vec![required("test", Success), check("bot", Pending)]);
    let base = eval(&baseline(AwaitingBaseline::All), &initial, &[]);
    assert_eq!(base.changes, vec![]);
    let done = with_checks(vec![required("test", Success), check("bot", Success)]);
    let settled = eval(&base.next, &done, &[]);
    assert_eq!(
        settled.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: false
        }]
    );
    assert_eq!(eval(&settled.next, &done, &[]).changes, vec![]);
}

#[test]
fn waits_for_workflow_approval_once_through_reads_that_miss_it_until_the_run_finishes() {
    let bot = check("bot", Success);
    let approval = Check {
        url: Some(run(1)),
        ..check("CI", ActionRequired)
    };
    let gated = with_checks(vec![bot.clone(), approval.clone()]);
    let first = eval(&watch(), &gated, &[]);
    assert_eq!(
        first.changes,
        vec![Change::ChecksAwaitingApproval(vec![approval.clone()])]
    );

    // GitHub's approval read can answer empty while the rest of the checks read fine.
    let missing = eval(&first.next, &with_checks(vec![bot.clone()]), &[]);
    assert_eq!(missing.changes, vec![]);
    assert!(!missing.next.passed);
    assert_eq!(eval(&missing.next, &gated, &[]).changes, vec![]);
    let later = Check {
        url: Some(run(2)),
        ..check("Preview", ActionRequired)
    };
    assert_eq!(
        eval(
            &missing.next,
            &with_checks(vec![bot.clone(), approval.clone(), later]),
            &[]
        )
        .changes,
        vec![]
    );
    let unnamed = Check {
        url: None,
        ..check("Docs", ActionRequired)
    };
    let named = with_checks(vec![bot.clone(), unnamed.clone()]);
    let alone = eval(&watch(), &named, &[]);
    assert_eq!(
        alone.changes,
        vec![Change::ChecksAwaitingApproval(vec![unnamed.clone()])]
    );
    let placeholder = Check {
        name: "Workflow approval status".into(),
        placeholder: true,
        ..unnamed.clone()
    };
    let unlisted = eval(
        &alone.next,
        &with_checks(vec![bot.clone(), placeholder]),
        &[],
    );
    assert_eq!(unlisted.changes, vec![]);
    assert!(!unlisted.next.passed);
    assert_eq!(eval(&unlisted.next, &named, &[]).changes, vec![]);
    let dropped = eval(&alone.next, &with_checks(vec![bot.clone()]), &[]);
    assert_eq!(dropped.changes, vec![]);
    assert!(!dropped.next.passed);
    assert_eq!(
        dropped.next.awaiting_approval,
        Some(vec!["Docs".to_owned()])
    );
    assert_eq!(eval(&dropped.next, &named, &[]).changes, vec![]);
    let named_pending = eval(
        &dropped.next,
        &with_checks(vec![
            Check {
                required: Some(true),
                ..bot.clone()
            },
            Check {
                status: Pending,
                ..unnamed.clone()
            },
        ]),
        &[],
    );
    assert_eq!(named_pending.changes, vec![]);
    assert!(!named_pending.next.passed);
    let named_done = with_checks(vec![
        bot.clone(),
        Check {
            status: Success,
            ..unnamed.clone()
        },
    ]);
    let named_finished = eval(&named_pending.next, &named_done, &[]);
    assert_eq!(
        named_finished.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: false
        }]
    );
    assert_eq!(named_finished.next.awaiting_approval, Some(vec![]));
    assert_eq!(eval(&named_finished.next, &named_done, &[]).changes, vec![]);
    let pushed = WatchRead {
        head_sha: Some("bbbbbbbbbb".into()),
        ..with_checks(vec![bot.clone()])
    };
    assert_eq!(
        eval(&missing.next, &pushed, &[]).changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: false
        }]
    );

    // Approved, the run's jobs carry their own names under the run's URL.
    let job = Check {
        url: Some(format!("{}/job/7", run(1))),
        ..check("lint", Success)
    };
    let pending = Check {
        url: Some(format!("{}/job/8", run(1))),
        ..check("test", Pending)
    };
    let req = Check {
        required: Some(true),
        ..bot.clone()
    };
    let running = eval(
        &missing.next,
        &with_checks(vec![req.clone(), job.clone(), pending.clone()]),
        &[],
    );
    assert_eq!(running.changes, vec![]);
    assert!(!running.next.passed);
    assert_eq!(running.next.awaiting_approval, Some(vec![run(1)]));
    let overlap = eval(
        &running.next,
        &with_checks(vec![
            req.clone(),
            job.clone(),
            Check {
                url: Some(format!("{}/job/9", run(2))),
                ..pending.clone()
            },
        ]),
        &[],
    );
    assert_eq!(overlap.changes, vec![]);
    assert!(!overlap.next.passed);
    assert_eq!(overlap.next.awaiting_approval, Some(vec![run(1)]));
    let unlinked = eval(
        &overlap.next,
        &with_checks(vec![
            req.clone(),
            job.clone(),
            Check {
                url: None,
                ..pending.clone()
            },
        ]),
        &[],
    );
    assert_eq!(unlinked.changes, vec![]);
    assert!(!unlinked.next.passed);
    assert_eq!(unlinked.next.awaiting_approval, Some(vec![run(1)]));
    let advisory = eval(
        &unlinked.next,
        &with_checks(vec![
            req.clone(),
            job.clone(),
            Check {
                url: Some("https://ci.example/test".into()),
                ..pending.clone()
            },
        ]),
        &[],
    );
    assert_eq!(
        advisory.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: true
        }]
    );
    assert_eq!(advisory.next.awaiting_approval, Some(vec![]));
    let completed = with_checks(vec![
        req.clone(),
        job.clone(),
        Check {
            status: Success,
            ..pending.clone()
        },
    ]);
    let finished = eval(&unlinked.next, &completed, &[]);
    assert_eq!(
        finished.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: true
        }]
    );
    assert_eq!(finished.next.awaiting_approval, Some(vec![]));
    assert_eq!(eval(&finished.next, &completed, &[]).changes, vec![]);

    let done = eval(&missing.next, &with_checks(vec![bot, job]), &[]);
    assert_eq!(
        done.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: false
        }]
    );
}

#[test]
fn reports_each_failure_at_once_even_while_another_check_never_finishes() {
    let bot = check("CodeRabbit", Pending);
    let first = with_checks(vec![
        check("lint", Failure),
        check("test", Pending),
        bot.clone(),
    ]);
    let lint = eval(&watch(), &first, &[]);
    assert_eq!(
        lint.changes,
        vec![Change::ChecksFailed(vec![check("lint", Failure)])]
    );
    assert_eq!(eval(&lint.next, &first, &[]).changes, vec![]);

    let second = with_checks(vec![check("lint", Failure), check("test", Failure), bot]);
    let test = eval(&lint.next, &second, &[]);
    assert_eq!(
        test.changes,
        vec![Change::ChecksFailed(vec![check("test", Failure)])]
    );

    let rerun = eval(&test.next, &first, &[]);
    assert_eq!(eval(&rerun.next, &second, &[]).changes.len(), 1);

    let pushed = WatchRead {
        head_sha: Some("bbbbbbbbbb".into()),
        ..second.clone()
    };
    assert_eq!(eval(&test.next, &pushed, &[]).changes.len(), 1);

    let approval = Check {
        url: Some(run(1)),
        ..check("CI", ActionRequired)
    };
    let gated = with_checks(vec![approval.clone(), check("lint", Failure)]);
    assert_eq!(
        eval(&watch(), &gated, &[]).changes,
        vec![
            Change::ChecksFailed(vec![check("lint", Failure)]),
            Change::ChecksAwaitingApproval(vec![approval]),
        ]
    );
}

#[test]
fn reports_passed_once_the_required_checks_pass_whatever_the_others_do() {
    let green = with_checks(vec![
        required("test", Success),
        required("lint", Success),
        check("bot", Pending),
    ]);
    let passed = eval(&watch(), &green, &[]);
    assert_eq!(
        passed.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: true
        }]
    );
    assert_eq!(eval(&passed.next, &green, &[]).changes, vec![]);

    let plain = with_checks(vec![check("test", Success), check("bot", Pending)]);
    assert_eq!(eval(&watch(), &plain, &[]).changes, vec![]);
}

#[test]
fn checks_passing_again_after_a_pending_read_is_not_news() {
    for is_required in [false, true] {
        let at = |status| {
            with_checks(vec![Check {
                required: Some(is_required),
                ..check("test", status)
            }])
        };
        let passed = eval(&watch(), &at(Success), &[]);
        assert_eq!(
            passed.changes,
            vec![Change::ChecksPassed {
                count: 1,
                required: is_required
            }]
        );
        let rerun = eval(&passed.next, &at(Pending), &[]);
        assert_eq!(rerun.changes, vec![]);
        assert_eq!(eval(&rerun.next, &at(Success), &[]).changes, vec![]);
    }
}

#[test]
fn wakes_again_when_the_other_checks_finish_after_the_required_ones_passed() {
    let early = with_checks(vec![required("test", Success), check("e2e", Pending)]);
    let first = eval(&watch(), &early, &[]);
    assert_eq!(
        first.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: true
        }]
    );
    let done = with_checks(vec![required("test", Success), check("e2e", Success)]);
    let last = eval(&first.next, &done, &[]);
    assert_eq!(kinds(&last.changes), vec!["checks-passed"]);
    assert_eq!(eval(&last.next, &done, &[]).changes, vec![]);
    // A later advisory job running and passing is not more news.
    let mut bot_pending = done.clone();
    bot_pending.checks.push(check("bot", Pending));
    let churn = eval(&last.next, &bot_pending, &[]);
    assert_eq!(churn.changes, vec![]);
    let mut bot_done = done.clone();
    bot_done.checks.push(check("bot", Success));
    assert_eq!(eval(&churn.next, &bot_done, &[]).changes, vec![]);

    // A pending check that turns required on the next read still finishes with one wake.
    let promoted = with_checks(vec![required("test", Success), required("e2e", Success)]);
    let gated = eval(&first.next, &promoted, &[]);
    assert_eq!(
        gated.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: true
        }]
    );
    assert_eq!(eval(&gated.next, &promoted, &[]).changes, vec![]);

    // Nothing else was pending when the required ones passed, so nothing more is owed.
    let green = eval(&watch(), &done, &[]);
    assert_eq!(
        green.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: true
        }]
    );
    assert_eq!(eval(&green.next, &bot_done, &[]).changes, vec![]);
}

#[test]
fn wakes_once_when_the_other_checks_finish_after_one_failed() {
    let labels = required("labels", Failure);
    let running = with_checks(vec![
        labels.clone(),
        required("test", Pending),
        required("docs", Pending),
    ]);
    let failure = eval(&watch(), &running, &[]);
    assert_eq!(
        failure.changes,
        vec![Change::ChecksFailed(vec![labels.clone()])]
    );
    assert_eq!(eval(&failure.next, &running, &[]).changes, vec![]);

    let done = with_checks(vec![
        labels.clone(),
        required("test", Success),
        required("docs", Skipped),
    ]);
    let finished = eval(&failure.next, &done, &[]);
    assert_eq!(
        finished.changes,
        vec![Change::ChecksFinished {
            passed: 1,
            failing: vec![labels.clone()]
        }]
    );
    assert_eq!(
        message(&finished, finished.next.head_sha.as_deref())
            .notification
            .outcome,
        NotificationOutcome::Failed
    );
    assert_eq!(eval(&finished.next, &done, &[]).changes, vec![]);

    let mut bot_pending = done.clone();
    bot_pending.checks.push(check("bot", Pending));
    let churn = eval(&finished.next, &bot_pending, &[]);
    assert_eq!(churn.changes, vec![]);
    let mut bot_done = done.clone();
    bot_done.checks.push(check("bot", Success));
    assert_eq!(eval(&churn.next, &bot_done, &[]).changes, vec![]);

    // A watch started after the failure is still owed the news that the rest finished.
    let late = eval(&baseline(AwaitingBaseline::All), &running, &[]);
    assert_eq!(late.changes, vec![]);
    assert_eq!(eval(&late.next, &done, &[]).changes, finished.changes);
}

#[test]
fn wakes_when_a_rerun_finishes_while_another_failure_still_blocks_the_checks() {
    let labels = check("labels", Failure);
    let test = check("test", Failure);
    let both = with_checks(vec![labels.clone(), test.clone()]);
    let failed = eval(&watch(), &both, &[]);
    assert_eq!(
        failed.changes,
        vec![Change::ChecksFailed(vec![labels.clone(), test])]
    );
    assert_eq!(eval(&failed.next, &both, &[]).changes, vec![]);

    let rerun = eval(
        &failed.next,
        &with_checks(vec![labels.clone(), check("test", Pending)]),
        &[],
    );
    assert_eq!(rerun.changes, vec![]);
    let recovered = with_checks(vec![labels.clone(), check("test", Success)]);
    let finished = Change::ChecksFinished {
        passed: 1,
        failing: vec![labels.clone()],
    };
    assert_eq!(
        eval(&rerun.next, &recovered, &[]).changes,
        vec![finished.clone()]
    );
    // A rerun that starts and ends between two reads is the same news.
    assert_eq!(
        eval(&failed.next, &recovered, &[]).changes,
        vec![finished.clone()]
    );
    let pushed = WatchRead {
        head_sha: Some("bbbbbbbbbb".into()),
        ..recovered
    };
    assert_eq!(
        eval(&rerun.next, &pushed, &[]).changes,
        vec![Change::ChecksFailed(vec![labels]), finished]
    );
}

#[test]
fn reports_passed_once_more_for_a_check_that_shows_up_already_passed_where_none_is_required() {
    let first = eval(&watch(), &with_checks(vec![check("test", Success)]), &[]);
    assert_eq!(
        first.changes,
        vec![Change::ChecksPassed {
            count: 1,
            required: false
        }]
    );
    let both = with_checks(vec![check("test", Success), check("e2e", Success)]);
    let second = eval(&first.next, &both, &[]);
    assert_eq!(
        second.changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: false
        }]
    );
    // A check list that varies between reads must not wake again and again.
    let flipped = eval(
        &second.next,
        &with_checks(vec![check("test", Success)]),
        &[],
    );
    assert_eq!(flipped.changes, vec![]);
    assert_eq!(eval(&flipped.next, &both, &[]).changes, vec![]);

    // Advisory names told earlier do not hide a check that later turns required.
    let promoted = eval(
        &second.next,
        &with_checks(vec![required("test", Success), check("e2e", Success)]),
        &[],
    );
    assert_eq!(promoted.changes, vec![]);
    let gated = with_checks(vec![
        required("test", Success),
        required("e2e", Success),
        check("deploy", Pending),
    ]);
    assert_eq!(
        eval(&promoted.next, &gated, &[]).changes,
        vec![Change::ChecksPassed {
            count: 2,
            required: true
        }]
    );
}

#[test]
fn reports_edits_after_the_watermark_once_and_counts_them_toward_the_wake_limit() {
    let old = remark(
        "greptile[bot]",
        "2026-10-02T11:00:00Z",
        "Please rename this.",
    );
    let watching = PullRequestWatch {
        head_sha: Some("aaaaaaaaaa".into()),
        remark_ids: vec![old.id.clone()],
        wakes: WAKE_LIMIT - 1,
        ..watch()
    };
    assert_eq!(
        eval(&watching, &detail(), std::slice::from_ref(&old)).changes,
        vec![]
    );
    let edited = Remark {
        edited_at: Some("2026-10-02T12:06:00Z".into()),
        ..old.clone()
    };
    let report = eval(&watching, &detail(), std::slice::from_ref(&edited));
    assert_eq!(report.changes, vec![Change::Remarks(vec![edited.clone()])]);
    assert_eq!(report.next.remarks_through, "2026-10-02T12:06:00Z");
    assert_eq!(report.next.remark_ids, vec![old.id.clone()]);
    assert!(report.exhausted);
    assert_eq!(
        eval(&report.next, &detail(), std::slice::from_ref(&edited)).changes,
        vec![]
    );
    let late = Remark {
        id: "late".into(),
        ..edited.clone()
    };
    assert_eq!(
        eval(&report.next, &detail(), &[edited, late.clone()]).changes,
        vec![Change::Remarks(vec![late])]
    );
}

#[test]
fn does_not_treat_a_failed_check_read_as_a_rerun() {
    let failed = with_checks(vec![check("lint", Failure)]);
    let reported = eval(&watch(), &failed, &[]);
    assert_eq!(reported.changes.len(), 1);
    let unreadable = eval(&reported.next, &with_checks(vec![]), &[]);
    assert_eq!(eval(&unreadable.next, &failed, &[]).changes, vec![]);
}

#[test]
fn reports_remarks_from_others_once_and_never_the_agents_own() {
    let comments = vec![
        remark(
            "agent-user",
            "2026-10-02T12:05:00Z",
            "Fixed in the latest push.",
        ),
        remark(
            "macroscope-app[bot]",
            "2026-10-02T12:06:00Z",
            "Please rename this.",
        ),
        remark("reviewer", "2026-10-02T11:00:00Z", "Older than the watch."),
    ];
    let report = eval(&watch(), &detail(), &comments);
    assert_eq!(
        report.changes,
        vec![Change::Remarks(vec![comments[1].clone()])]
    );
    assert_eq!(report.next.remarks_through, "2026-10-02T12:06:00Z");
    assert_eq!(eval(&report.next, &detail(), &comments).changes, vec![]);
}

#[test]
fn keeps_other_replies_and_outcomes_actionable_beside_coderabbit_review_progress() {
    let bodies = [
        code_rabbit_reply("Full review triggered.", "Actions performed"),
        code_rabbit_reply("Unable to review.", "Action not completed"),
        code_rabbit_reply("Here is the answer to your question.", "Action performed"),
        "Review triggered.".to_owned(),
        code_rabbit_reply("Review triggered.", "Action performed")
            .replace("<!-- This is an auto-generated reply by CodeRabbit -->", ""),
    ];
    let mut comments: Vec<Remark> = bodies
        .iter()
        .enumerate()
        .map(|(index, body)| Remark {
            id: format!("coderabbit-{index}"),
            ..remark("coderabbitai[bot]", "2026-10-02T12:06:00Z", body)
        })
        .collect();
    comments.push(remark("other-bot[bot]", "2026-10-02T12:06:00Z", &bodies[0]));
    comments.push(remark("reviewer", "2026-10-02T12:06:00Z", &bodies[0]));
    let report = eval(&watch(), &detail(), &comments);
    assert_eq!(
        report.changes,
        vec![Change::Remarks(comments[1..].to_vec())]
    );
    assert_eq!(eval(&report.next, &detail(), &comments).changes, vec![]);
}

#[test]
fn quotes_a_remarks_text_without_its_html_tags() {
    let body = "<a href=\"https://app.coderabbit.ai/change-stack/o/r/pull/1?cs_source=review_comment\"><picture><source media=\"(prefers-color-scheme: dark)\" srcset=\"https://coderabbit.ai/badge-dark.svg\"><img alt=\"Severity > `Minor`\" src=\"https://coderabbit.ai/badge.svg\"></picture></a>\r\n\r\n_⚠️ Potential issue_ | _🟠 Major_\r\n\r\n**Guard the empty list.**";
    let report = eval(
        &watch(),
        &detail(),
        &[remark("reviewer", "2026-10-02T12:06:00Z", body)],
    );
    let text = message(&report, None).text;
    assert!(
        text.contains(": \"_⚠️ Potential issue_ | _🟠 Major_ **Guard the empty list.**\" "),
        "{text}"
    );
}

#[test]
fn snippets_keep_code_and_type_arguments_and_cut_long_text() {
    let quoted = |body: &str| {
        let report = eval(
            &watch(),
            &detail(),
            &[remark("reviewer", "2026-10-02T12:06:00Z", body)],
        );
        let text = message(&report, None).text;
        let start = text.find(": \"").expect("quoted") + 3;
        let end = text[start..].find("\" https://").expect("closed") + start;
        text[start..end].to_owned()
    };
    assert_eq!(
        quoted("Use `<b>` here, not <b>bold</b>."),
        "Use `<b>` here, not bold ."
    );
    assert_eq!(quoted("Return Vec<code> please"), "Return Vec<code> please");
    assert_eq!(
        quoted("Before\n\n```\n<div>kept</div>\n```\nafter <br> it"),
        "Before ``` <div>kept</div> ``` after it"
    );
    let long = "x".repeat(250);
    let cut = quoted(&long);
    assert_eq!(cut.chars().count(), 200);
    assert!(cut.ends_with("..."));
    // An emoji is never split.
    let emoji = format!("{}😀tail{}", "a".repeat(196), "b".repeat(20));
    assert_eq!(quoted(&emoji), format!("{}...", "a".repeat(196)));
}

#[test]
fn reports_a_conflict_once_until_the_branch_is_clean_again() {
    let conflicting = WatchRead {
        mergeability: Mergeability::Conflicting,
        ..detail()
    };
    let first = eval(&watch(), &conflicting, &[]);
    assert_eq!(first.changes, vec![Change::Conflicting]);
    let head_unread = WatchRead {
        head_sha: None,
        ..conflicting.clone()
    };
    let unread = eval(&first.next, &head_unread, &[]);
    assert_eq!(unread.changes, vec![]);
    assert_eq!(eval(&unread.next, &conflicting, &[]).changes, vec![]);
    let recomputing = eval(
        &first.next,
        &WatchRead {
            mergeability: Mergeability::Unknown,
            ..detail()
        },
        &[],
    );
    assert_eq!(eval(&recomputing.next, &conflicting, &[]).changes, vec![]);
    let clean = eval(&first.next, &detail(), &[]);
    assert_eq!(
        eval(&clean.next, &conflicting, &[]).changes,
        vec![Change::Conflicting]
    );
    let recomputed = eval(
        &first.next,
        &WatchRead {
            head_sha: Some("bbbbbbbbbb".into()),
            mergeability: Mergeability::Unknown,
            ..detail()
        },
        &[],
    );
    assert_eq!(
        eval(
            &recomputed.next,
            &WatchRead {
                head_sha: Some("bbbbbbbbbb".into()),
                mergeability: Mergeability::Conflicting,
                ..detail()
            },
            &[]
        )
        .changes,
        vec![Change::Conflicting]
    );
}

#[test]
fn reports_each_merge_queue_removal_once_while_the_head_checks_stay_green() {
    let green = with_checks(vec![check("test", Success)]);
    let watching = eval(&watch(), &green, &[]).next;
    let removed = |id: &str, removed_at: &str| WatchRead {
        merge_queue_removal: Some(MergeQueueRemoval {
            id: id.into(),
            removed_at: removed_at.into(),
            reason: Some("Merge conflict".into()),
        }),
        ..green.clone()
    };
    let queue_news = Change::MergeQueueRemoved {
        reason: Some("Merge conflict".into()),
    };
    let dropped = removed("first", "2026-10-02T12:10:00Z");
    let first = eval(&watching, &dropped, &[]);
    assert_eq!(first.changes, vec![queue_news.clone()]);
    let wake = message(&first, first.next.head_sha.as_deref());
    assert_eq!(
        serde_json::to_value(&wake.notification).unwrap(),
        json!({"source": {"kind": "monitor"}, "outcome": "failed", "summary": "#1: removed from merge queue"})
    );
    assert_eq!(eval(&first.next, &dropped, &[]).changes, vec![]);
    // A read without queue news keeps the removal already told.
    let quiet = eval(&first.next, &green, &[]);
    assert_eq!(eval(&quiet.next, &dropped, &[]).changes, vec![]);

    let again = removed("second", "2026-10-02T12:20:00Z");
    assert_eq!(eval(&first.next, &again, &[]).changes.len(), 1);
    let before = removed("before", "2026-10-02T11:00:00Z");
    let base = eval(
        &PullRequestWatch {
            head_sha: watching.head_sha.clone(),
            passed: true,
            passed_checks: watching.passed_checks.clone(),
            ..watch()
        },
        &before,
        &[],
    );
    assert_eq!(base.changes, vec![]);
    for prior in [&watching, &base.next] {
        let skewed = eval(prior, &removed("new", "2026-10-02T11:59:58Z"), &[]);
        assert_eq!(skewed.changes, vec![queue_news.clone()]);
        assert_eq!(
            eval(&skewed.next, &removed("new", "2026-10-02T11:59:58Z"), &[]).changes,
            vec![]
        );
    }
}

#[test]
fn stays_quiet_when_the_queue_lets_go_of_a_pull_request_by_merging_it() {
    let watching = eval(&watch(), &detail(), &[]).next;
    let merging = WatchRead {
        merge_queue_removal: Some(MergeQueueRemoval {
            id: "landed".into(),
            removed_at: "2026-10-02T12:10:00Z".into(),
            reason: Some("merged".into()),
        }),
        ..detail()
    };
    let read = eval(&watching, &merging, &[]);
    assert_eq!(read.changes, vec![]);
    assert_eq!(
        read.next.merge_queue_removal_id,
        Some(Some("landed".into()))
    );
}

#[test]
fn stops_after_the_wake_limit_unless_the_head_moves() {
    let comments = [remark(
        "reviewer",
        "2026-10-02T12:10:00Z",
        "Please rename this.",
    )];
    let tired = PullRequestWatch {
        head_sha: Some("aaaaaaaaaa".into()),
        wakes: WAKE_LIMIT - 1,
        ..watch()
    };
    assert!(eval(&tired, &detail(), &comments).exhausted);
    let pushed = eval(
        &tired,
        &WatchRead {
            head_sha: Some("cccccccccc".into()),
            ..detail()
        },
        &comments,
    );
    assert!(!pushed.exhausted);
    assert_eq!(pushed.next.wakes, 1);
}

#[test]
fn starts_the_no_checks_clock_while_a_fresh_watch_awaits_its_baseline() {
    let mut current = baseline(AwaitingBaseline::All);
    let mut told = vec![];
    for minute in (0..=60).step_by(10) {
        let report = evaluate(&current, &with_checks(vec![]), Some(&[]), minute * 60_000);
        told.extend(report.changes.iter().map(Change::kind));
        current = report.next;
    }
    assert_eq!(told, vec!["no-checks"]);
}

#[test]
fn a_cancelled_check_is_named_with_its_status() {
    let report = eval(&watch(), &with_checks(vec![check("lint", Cancelled)]), &[]);
    let text = message(&report, Some("aaaaaaaaaa")).text;
    assert_eq!(
        text,
        "Update on pull request #1 (https://github.com/o/r/pull/1), which T3 Code is watching for you:\n\
         - Checks failed on aaaaaaa:\n\
         \x20 - lint (cancelled) https://ci.example/lint\n\
         \n\
         Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox."
    );
}

#[test]
fn end_messages_say_how_the_pull_request_ended() {
    let merged = end_message(
        7,
        "https://github.com/o/r/pull/7",
        true,
        "main",
        Some("abcdef0123"),
        Some("octo"),
    );
    assert_eq!(
        merged.text,
        "Pull request #7 (https://github.com/o/r/pull/7) was merged into main by octo as abcdef0, so T3 Code stopped watching it."
    );
    assert_eq!(merged.notification.outcome, NotificationOutcome::Completed);
    assert_eq!(merged.notification.summary, "#7: merged, stopped watching");
    let closed = end_message(
        7,
        "https://github.com/o/r/pull/7",
        false,
        "main",
        None,
        None,
    );
    assert_eq!(
        closed.text,
        "Pull request #7 (https://github.com/o/r/pull/7) was closed without merging, so T3 Code stopped watching it. If it is reopened, call watch_pull_request to watch it again."
    );
    assert_eq!(closed.notification.outcome, NotificationOutcome::Updated);
}

#[test]
fn several_wakes_combine_with_the_closing_said_once() {
    let failed = eval(&watch(), &with_checks(vec![check("lint", Failure)]), &[]);
    let passed = eval(&watch(), &with_checks(vec![check("test", Success)]), &[]);
    let one = watch_message(1, "https://github.com/o/r/pull/1", "main", None, &failed);
    let two = watch_message(2, "https://github.com/o/r/pull/2", "main", None, &passed);
    let both = combine_wakes(&[one.clone(), two.clone()]);
    let closing = "\n\nLook into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";
    assert_eq!(
        both.text,
        format!(
            "{}\n\n{}\n\nLook into each item and act on it as your task requires. Each PR T3 Code still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.",
            one.text.strip_suffix(closing).unwrap(),
            two.text.strip_suffix(closing).unwrap()
        )
    );
    assert_eq!(both.notification.outcome, NotificationOutcome::Failed);
    assert_eq!(
        both.notification.summary,
        "#1: checks failed; #2: checks passed"
    );
    assert_eq!(combine_wakes(std::slice::from_ref(&one)), one);
}

// --- Finding an item of the pull request in a wake (Kiln's own) ---

const PR1: &str = "https://github.com/o/r/pull/1";
const HEAD: Option<&str> = Some("aaaaaaaaaa");

/// What is told when these changes were found at `head`.
fn told(changes: Vec<Change>, head: Option<&str>) -> Told {
    let report = kiln_domain::pull_request_watch::Report {
        changes,
        next: watch(),
        exhausted: false,
    };
    Told::in_wakes([message(&report, head).text.as_str()])
}

fn failing(name: &str) -> Vec<Check> {
    vec![check(name, Failure)]
}

#[test]
fn a_wake_tells_of_the_checks_that_failed_on_its_commit() {
    let changes = vec![Change::ChecksFailed(vec![
        check("lint", Failure),
        check("Build (linux) https://x", Cancelled),
        Check {
            url: None,
            ..check("no page", Failure)
        },
    ])];
    let wake = told(changes.clone(), HEAD);
    let tells = |check: &Check| wake.of_check(1, PR1, HEAD, check);
    assert!(tells(&check("lint", Failure)));
    assert!(tells(&check("Build (linux) https://x", Cancelled)));
    assert!(tells(&Check {
        url: None,
        ..check("no page", Failure)
    }));
    // Another check, another outcome, and another run of the same check.
    assert!(!tells(&check("test", Failure)));
    assert!(!tells(&check("lint", Cancelled)));
    assert!(!tells(&Check {
        url: Some("https://ci.example/lint/2".into()),
        ..check("lint", Failure)
    }));

    let lint = check("lint", Failure);
    assert!(wake.of_check(1, PR1, Some("aaaaaaabbb"), &lint));
    assert!(!wake.of_check(1, PR1, Some("bbbbbbbbbb"), &lint));
    assert!(!wake.of_check(1, PR1, None, &lint));
    assert!(!wake.of_check(1, PR1, Some(""), &lint));
    // Another pull request, though its number may be the same.
    assert!(!wake.of_check(11, "https://github.com/o/r/pull/11", HEAD, &lint));
    assert!(!wake.of_check(1, "https://github.com/o/other/pull/1", HEAD, &lint));
    // A wake that doesn't know its commit.
    let unstamped = told(changes, None);
    assert!(!unstamped.of_check(1, PR1, None, &lint));
    assert!(!unstamped.of_check(1, PR1, HEAD, &lint));
}

#[test]
fn a_wake_tells_of_the_checks_still_failing_when_all_have_finished() {
    let wake = told(
        vec![Change::ChecksFinished {
            passed: 3,
            failing: failing("lint"),
        }],
        HEAD,
    );
    assert!(wake.of_check(1, PR1, HEAD, &check("lint", Failure)));
    assert!(!wake.of_check(1, PR1, Some("bbbbbbbbbb"), &check("lint", Failure)));
}

#[test]
fn a_check_told_by_its_own_name_is_known_with_its_workflows() {
    // The tab puts the workflow first when two have a job of the same name; the wake may not.
    let wake = told(vec![Change::ChecksFailed(failing("build"))], HEAD);
    let named = |name: &str, url: Option<&str>| Check {
        url: url.map(str::to_owned),
        ..check(name, Failure)
    };
    let page = Some("https://ci.example/build");
    assert!(wake.of_check(1, PR1, HEAD, &named("CI / build", page)));
    assert!(wake.of_check(1, PR1, HEAD, &named("CI / Nightly / build", page)));
    assert!(!wake.of_check(
        1,
        PR1,
        HEAD,
        &named("CI / build", Some("https://ci.example/2"))
    ));
    assert!(!wake.of_check(1, PR1, HEAD, &named("rebuild", page)));
    // Without a page, nothing says that it is this one.
    let wake = told(vec![Change::ChecksFailed(vec![named("build", None)])], HEAD);
    assert!(!wake.of_check(1, PR1, HEAD, &named("CI / build", None)));
}

#[test]
fn a_wake_tells_of_its_comments_on_any_commit() {
    let quoting = Remark {
        body: format!("- Checks failed on aaaaaaa:\n  - lint https://ci.example/lint {PR1}#quoted"),
        ..remark("octo", STARTED, "")
    };
    let verdict = Remark {
        path: None,
        review_state: Some("CHANGES_REQUESTED".into()),
        ..remark("sam", STARTED, "")
    };
    let unlinked = Remark {
        url: None,
        ..remark("ghost", STARTED, &format!("{PR1}#unlinked"))
    };
    let wake = told(
        vec![Change::Remarks(vec![quoting, verdict, unlinked])],
        None,
    );
    assert!(wake.of_comment(1, PR1, &format!("{PR1}#octo")));
    assert!(wake.of_comment(1, PR1, &format!("{PR1}#sam")));
    for other in ["octo2", "oct", "quoted", "unlinked"] {
        assert!(
            !wake.of_comment(1, PR1, &format!("{PR1}#{other}")),
            "{other}"
        );
    }
    assert!(!wake.of_comment(1, PR1, ""));
    assert!(!wake.of_comment(2, "https://github.com/o/r/pull/2", &format!("{PR1}#octo")));
    // What a comment says is not a failed check.
    assert!(!wake.of_check(1, PR1, HEAD, &check("lint", Failure)));
}

#[test]
fn only_what_a_wake_names_is_told() {
    let checks: Vec<Check> = (1..=12)
        .map(|n| check(&format!("job{n}"), Failure))
        .collect();
    let wake = told(
        vec![
            Change::ChecksFailed(checks.clone()),
            Change::ChecksAwaitingApproval(vec![check("deploy", ActionRequired)]),
            Change::Conflicting,
        ],
        HEAD,
    );
    let named: Vec<bool> = checks
        .iter()
        .map(|check| wake.of_check(1, PR1, HEAD, check))
        .collect();
    // A wake names 10 and counts the rest.
    assert_eq!(named, [[true; 10].as_slice(), &[false; 2]].concat());
    // Waiting for a person's approval is not a failure.
    assert!(!wake.of_check(1, PR1, HEAD, &check("deploy", Failure)));

    let quiet = told(vec![Change::NeedsRebase, Change::Conflicting], HEAD);
    assert!(quiet.is_empty());
    let merged = end_message(1, PR1, true, "main", None, None);
    assert!(Told::in_wakes([merged.text.as_str()]).is_empty());
    assert!(Told::in_wakes([]).is_empty());
}

#[test]
fn each_pull_request_of_a_combined_wake_is_told_its_own() {
    let wake_for = |number: u64, exhausted: bool, changes: Vec<Change>| {
        let report = kiln_domain::pull_request_watch::Report {
            changes,
            next: watch(),
            exhausted,
        };
        let url = format!("https://github.com/o/r/pull/{number}");
        watch_message(number, &url, "main", HEAD, &report)
    };
    let both = combine_wakes(&[
        wake_for(1, false, vec![Change::ChecksFailed(failing("lint"))]),
        end_message(3, "https://github.com/o/r/pull/3", true, "main", None, None),
        wake_for(
            2,
            true,
            vec![
                Change::ChecksFailed(failing("test")),
                Change::Remarks(vec![remark("octo", STARTED, "Why?")]),
            ],
        ),
    ]);
    let later = wake_for(1, false, vec![Change::ChecksFailed(failing("docs"))]);
    let wakes = Told::in_wakes([both.text.as_str(), later.text.as_str()]);
    let of = |number: u64, name: &str| {
        let url = format!("https://github.com/o/r/pull/{number}");
        wakes.of_check(number, &url, HEAD, &check(name, Failure))
    };
    assert_eq!(
        [of(1, "lint"), of(1, "test"), of(1, "docs")],
        [true, false, true]
    );
    assert_eq!(
        [of(2, "lint"), of(2, "test"), of(2, "docs")],
        [false, true, false]
    );
    let comment = format!("{PR1}#octo");
    assert!(!wakes.of_comment(1, PR1, &comment));
    assert!(wakes.of_comment(2, "https://github.com/o/r/pull/2", &comment));
}

// --- Pending background work (`orchestrationV2PendingBackgroundWork.ts` `pullRequestWatchTasks`) ---

use kiln_domain::pull_request_watch::with_watch_tasks;
use kiln_protocol::orchestration::{
    PendingBackgroundTask, PendingBackgroundTaskKind, PullRequestLink, WatchUntil,
};

fn pr_link(number: u64, source: &str, watch: Option<PullRequestWatch>) -> PullRequestLink {
    let mut link: PullRequestLink = serde_json::from_value(json!({
        "host": "GitHub.com",
        "repository": "Acme/App",
        "number": number,
        "url": format!("https://github.com/Acme/App/pull/{number}"),
        "source": source,
        "linkedAt": STARTED,
        "snapshot": null,
        "stack": null,
    }))
    .unwrap();
    link.watch = watch;
    link
}

fn watch_task(number: u64, awaited: bool) -> PendingBackgroundTask {
    serde_json::from_value(json!({
        "kind": "monitor",
        "taskId": format!("pull-request-watch:github.com/acme/app#{number}"),
        "description": format!("Watching pull request #{number}"),
    }))
    .map(|mut task: PendingBackgroundTask| {
        task.awaited = awaited.then_some(true);
        task
    })
    .unwrap()
}

#[test]
fn a_watched_pull_request_is_pending_work_that_holds_while_its_checks_run() {
    let finished = PullRequestWatch {
        checks_pending: Some(false),
        ..watch()
    };
    let until_merged = PullRequestWatch {
        until: Some(WatchUntil::Merged),
        ..finished.clone()
    };
    let links = [
        pr_link(1, "manual", Some(watch())),
        pr_link(2, "manual", Some(finished)),
        pr_link(3, "agent", Some(until_merged)),
        pr_link(4, "manual", None),
        pr_link(5, "stack-dismissed", Some(watch())),
    ];
    let provider = serde_json::from_value::<PendingBackgroundTask>(json!({
        "kind": "command", "taskId": "bash-1",
    }))
    .unwrap();

    assert_eq!(
        with_watch_tasks(vec![provider.clone()], &links, false),
        vec![
            provider,
            watch_task(1, true),
            watch_task(2, false),
            watch_task(3, true)
        ]
    );
    assert_eq!(watch_task(1, true).kind, PendingBackgroundTaskKind::Monitor);
}

#[test]
fn a_merged_pull_requests_watch_holds_until_its_read_wakes_the_agent() {
    let mut link = pr_link(
        7,
        "manual",
        Some(PullRequestWatch {
            checks_pending: Some(false),
            ..watch()
        }),
    );
    link.snapshot = Some(
        serde_json::from_value(json!({
            "state": "merged", "title": "t", "headBranch": "h", "baseBranch": "main",
            "isDraft": false, "updatedAt": null, "syncedAt": STARTED,
        }))
        .unwrap(),
    );
    assert_eq!(
        with_watch_tasks(vec![], &[link], false),
        vec![watch_task(7, true)]
    );
}

#[test]
fn an_active_run_reports_no_watch_work() {
    let links = [pr_link(1, "manual", Some(watch()))];
    assert_eq!(with_watch_tasks(vec![], &links, true), vec![]);
}

//! What **Fix all in this thread** writes, against what T3 Code's own `buildFixFindingsHandoff`
//! and `reviewCommentContextRecord` made of the same input (`fixtures/pull_request_fix_all.json`,
//! from `afdba59e`).

use kiln_protocol::composer_context::pull_request_fix::{Finding, FixAll, PullRequestContext};
use kiln_protocol::pull_request::{PullRequestComment, PullRequestReviewThread};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Fixture {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    input: PullRequestContext,
    checks: Vec<Value>,
    reviews: Vec<PullRequestComment>,
    threads: Vec<PullRequestReviewThread>,
    truncated: bool,
    prompt: String,
    records: Vec<Value>,
}

impl Case {
    fn read() -> Vec<Case> {
        let fixture = include_str!("fixtures/pull_request_fix_all.json");
        serde_json::from_str::<Fixture>(fixture).unwrap().cases
    }

    fn named(name: &str) -> Case {
        Self::read().into_iter().find(|c| c.name == name).unwrap()
    }

    /// Its checks, then its reviews, then its threads.
    fn fix_all(&self) -> FixAll {
        let checks = self.checks.iter().map(|check| Finding::Check {
            name: check["name"].as_str().unwrap(),
            description: check["description"].as_str(),
        });
        let findings: Vec<_> = checks
            .chain(self.reviews.iter().map(Finding::Review))
            .chain(self.threads.iter().map(Finding::Thread))
            .collect();
        self.input.fix_all(&findings, self.truncated)
    }
}

#[test]
fn the_prompt_and_attachments_for_all_findings_are_t3s() {
    for case in Case::read() {
        let handoff = case.fix_all().handoff;
        assert_eq!(handoff.prompt, case.prompt, "{}", case.name);
        let records: Vec<Value> = handoff.attachments.iter().map(|a| a.record()).collect();
        assert_eq!(records, case.records, "{}", case.name);
    }
}

#[test]
fn it_tells_which_findings_the_request_holds() {
    // 7 checks, 6 reviews and 8 threads: the first thread is left out.
    let fix = Case::named("one too many").fix_all();
    let held: Vec<usize> = (0..13).chain(14..21).collect();
    assert_eq!((fix.included, fix.omitted), (held, 1));

    // 23 checks, a review and 2 threads.
    let fix = Case::named("more checks than the limit").fix_all();
    assert_eq!((fix.included, fix.omitted), ((3..23).collect(), 6));

    // A check, then three threads of which only the second says anything a reader sees.
    let fix = Case::named("threads without words are not findings").fix_all();
    assert_eq!((fix.included, fix.omitted), (vec![0, 2], 0));

    let fix = Case::named("only threads without words").fix_all();
    assert_eq!((fix.included, fix.omitted), (vec![], 0));
}

#[test]
fn the_order_in_which_kinds_are_listed_changes_nothing() {
    let case = Case::named("one of each");
    let [review] = &case.reviews[..] else {
        panic!("one review")
    };
    let [thread] = &case.threads[..] else {
        panic!("one thread")
    };
    let findings = [
        Finding::Thread(thread),
        Finding::Check {
            name: "Linux",
            description: Some("Failing after 3m"),
        },
        Finding::Review(review),
        Finding::Check {
            name: "macOS",
            description: None,
        },
    ];
    let fix = case.input.fix_all(&findings, false);
    assert_eq!(fix.handoff.prompt, case.prompt);
    assert_eq!(fix.included, [0, 1, 2, 3]);
}

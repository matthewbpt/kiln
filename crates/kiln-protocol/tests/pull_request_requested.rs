//! Which findings of a pull request a message already asks to have fixed. The requests for all of
//! them are what T3 Code's `buildFixFindingsHandoff` wrote (`fixtures/pull_request_requested.json`,
//! from `afdba59e`).

use kiln_protocol::composer_context::Excerpt;
use kiln_protocol::composer_context::pull_request_fix::{Handoff, PullRequestContext};
use kiln_protocol::composer_context::pull_request_requested::{
    FindingOrigins, PullRequestName, RequestedFixes,
};
use kiln_protocol::pull_request::{PullRequestComment, PullRequestReviewThread};
use serde_json::{Value, json};

const URL: &str = "https://github.com/pingdotgg/t3code/pull/482";

fn pull_request(number: u64) -> PullRequestContext {
    serde_json::from_value(json!({
        "number": number, "title": "Fix the sidebar", "headBranch": "fix", "baseBranch": "main",
        "url": format!("https://github.com/pingdotgg/t3code/pull/{number}"),
        "state": "open", "isDraft": false,
    }))
    .unwrap()
}

const THIS: PullRequestName = PullRequestName {
    number: 482,
    url: URL,
    only_one: false,
};

fn thread(id: &str) -> PullRequestReviewThread {
    serde_json::from_value(json!({
        "id": id, "path": "src/lib.rs", "line": 12, "side": "right", "isResolved": false,
        "isOutdated": false, "comments": [],
    }))
    .unwrap()
}

fn review(author: &str, body: &str) -> PullRequestComment {
    serde_json::from_value(json!({
        "id": "r1", "author": {"login": author, "name": null, "avatarUrl": null}, "body": body,
        "createdAt": "2026-12-01T10:00:00Z", "url": null, "kind": "review", "path": null,
        "reviewState": "CHANGES_REQUESTED",
    }))
    .unwrap()
}

/// The message these requests add up to, and what goes with it.
fn message(start: &str, handoffs: &[Handoff]) -> (String, Vec<Excerpt>) {
    let text = handoffs
        .iter()
        .fold(start.to_owned(), |text, one| one.add_to(&text));
    let attached = handoffs.iter().flat_map(|one| one.attachments.clone());
    (text, attached.map(Excerpt::Review).collect())
}

#[test]
fn t3s_request_for_all_findings_holds_those_it_names_and_not_those_it_omits() {
    let t3: Value =
        serde_json::from_str(include_str!("fixtures/pull_request_requested.json")).unwrap();
    let held: Vec<Value> = t3
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let attached: Vec<Excerpt> = case["records"]
                .as_array()
                .unwrap()
                .iter()
                .map(|record| Excerpt::from_record(record).unwrap())
                .collect();
            let asked = RequestedFixes::of(case["text"].as_str().unwrap(), &attached);
            let list = |key: &str| case[key].as_array().unwrap().clone();
            let checks: Vec<Value> = list("checks")
                .into_iter()
                .filter(|check| {
                    let name = check["name"].as_str().unwrap();
                    asked.holds_check(&THIS, name, check["description"].as_str())
                })
                .map(|check| check["name"].clone())
                .collect();
            let reviews: Vec<Value> = list("comments")
                .into_iter()
                .filter(|review| {
                    asked.holds_review(&THIS, &serde_json::from_value(review.clone()).unwrap())
                })
                .map(|review| review["id"].clone())
                .collect();
            let threads: Vec<Value> = list("reviewThreads")
                .into_iter()
                .filter(|thread| asked.holds_thread(thread["id"].as_str().unwrap()))
                .map(|thread| thread["id"].clone())
                .collect();
            json!([checks, reviews, threads])
        })
        .collect();
    let jobs = |from: usize, to: usize| -> Vec<String> {
        (from..=to).map(|n| format!("job {n}")).collect()
    };
    assert_eq!(
        held,
        [
            json!([
                jobs(1, 12),
                ["r1", "r2", "r3", "r4", "r5"],
                ["PRRT_4", "PRRT_5", "PRRT_6"]
            ]),
            json!([jobs(2, 21), [], []]),
        ]
    );
    // The request names its pull request.
    let text = t3[1]["text"].as_str().unwrap();
    let asked = RequestedFixes::of(text, &[]);
    assert!(asked.holds_check(&THIS, "job 2", None));
    let other = PullRequestName {
        number: 48,
        url: "https://github.com/pingdotgg/t3code/pull/48",
        only_one: true,
    };
    assert!(!asked.holds_check(&other, "job 2", None));
}

#[test]
fn a_message_holds_the_single_findings_it_asks_for() {
    let pr = pull_request(482);
    let said = review("sam", "Add a test.\n<!-- hidden -->");
    let (text, attached) = message(
        "Keep it small.",
        &[
            pr.fix_check("Linux", Some("Failing after 3m")),
            pr.fix_check("build", None),
            pr.fix_thread(&thread("t1")),
            pr.fix_review(&said),
        ],
    );
    let asked = RequestedFixes::of(&text, &attached);
    assert!(asked.holds_check(&THIS, "Linux", Some("Failing after 3m")));
    assert!(asked.holds_check(&THIS, "build", None));
    assert!(asked.holds_thread("t1"));
    assert!(asked.holds_review(&THIS, &said));

    assert!(!asked.holds_check(&THIS, "Linu", None));
    assert!(!asked.holds_check(&THIS, "Linux", None));
    assert!(
        !asked.holds_check(&THIS, "sam", Some("Add a test.")),
        "a review is no check"
    );
    assert!(!asked.holds_thread("t2"));
    assert!(!asked.holds_review(&THIS, &review("sam", "Add two tests.")));
    // A status says how long it took: the same check, run again.
    assert!(asked.holds_check(&THIS, "Linux", Some("Failing after 4m")));
}

#[test]
fn text_written_around_a_request_does_not_hide_it() {
    let pr = pull_request(482);
    let (text, attached) = message("", &[pr.fix_check("Linux", None)]);
    for text in [
        format!("{text}Be quick."),
        format!("{text}\nBe quick."),
        format!("Hello.\n\n{text}\n\nBe quick."),
    ] {
        let asked = RequestedFixes::of(&text, &attached);
        assert!(asked.holds_check(&THIS, "Linux", None), "{text}");
    }
    // What the user quotes is not a request.
    for text in ["> Linux", "Failing checks:\n> Linux"] {
        let asked = RequestedFixes::of(text, &attached);
        assert!(!asked.holds_check(&THIS, "Linux", None), "{text}");
    }
}

#[test]
fn a_finding_without_its_link_or_its_quote_is_gone() {
    let pr = pull_request(482);
    let fixes = [pr.fix_thread(&thread("t1")), pr.fix_check("Linux", None)];
    let (text, attached) = message("", &fixes);
    let without_links = text.split(" [").next().unwrap();
    assert!(!RequestedFixes::of(without_links, &attached).holds_thread("t1"));
    assert!(!RequestedFixes::of(&text, &[]).holds_thread("t1"));
    let without_quote = text.replace("> Linux", "");
    assert!(!RequestedFixes::of(&without_quote, &attached).holds_check(&THIS, "Linux", None));
}

#[test]
fn a_check_belongs_to_the_pull_request_that_is_attached() {
    let (text, attached) = message("", &[pull_request(43).fix_check("Linux", None)]);
    let asked = RequestedFixes::of(&text, &attached);
    assert!(!asked.holds_check(&THIS, "Linux", None));
    let theirs = PullRequestName {
        number: 43,
        url: "https://github.com/pingdotgg/t3code/pull/43",
        only_one: false,
    };
    assert!(asked.holds_check(&theirs, "Linux", None));

    // With the attachment removed only a thread's one pull request can be meant.
    let bare = "Fix the failing check quoted below. Reproduce it locally first. The name is all the host reported, and the run may fail for a reason the code cannot show.\n> Linux";
    let asked = RequestedFixes::of(bare, &[]);
    assert!(!asked.holds_check(&THIS, "Linux", None));
    let only = PullRequestName {
        only_one: true,
        ..THIS
    };
    assert!(asked.holds_check(&only, "Linux", None));
}

#[test]
fn a_finding_asked_for_on_one_of_two_pull_requests_is_not_the_others() {
    let (ours, theirs) = (pull_request(482), pull_request(43));
    let linux = ours.fix_check("Linux", Some("Failing after 3m"));
    let windows = theirs.fix_check("Windows", None);
    let mut origins = FindingOrigins::default();
    origins.note(&linux);
    origins.note(&windows);
    let (text, attached) = message("", &[linux.clone(), windows]);
    let other = PullRequestName {
        number: 43,
        url: "https://github.com/pingdotgg/t3code/pull/43",
        only_one: false,
    };
    let held = |origins: &FindingOrigins| {
        let asked = RequestedFixes::of(&text, &attached).asked_on(origins);
        [THIS, other].map(|on| {
            (
                asked.holds_check(&on, "Linux", Some("Failing after 3m")),
                asked.holds_check(&on, "Windows", None),
            )
        })
    };
    assert_eq!(held(&origins), [(true, false), (false, true)]);
    // T3's own message doesn't say.
    assert_eq!(held(&FindingOrigins::default()), [(true, true); 2]);

    // Asked for on both, the text has it once.
    let again = theirs.fix_check("Linux", Some("Failing after 3m"));
    assert_eq!(again.add_to(&text), text);
    origins.note(&again);
    assert_eq!(held(&origins), [(true, false), (true, true)]);

    // One that was removed is forgotten.
    origins.keep_those_in(&text.replace("> Linux", ""));
    let mut windows_alone = FindingOrigins::default();
    windows_alone.note(&theirs.fix_check("Windows", None));
    assert_eq!(origins, windows_alone);
}

//! What **Fix in this thread** writes, against what T3 Code's own functions made of the same
//! input (`fixtures/pull_request_fixes.json`, from `afdba59e`): `buildFixFindingHandoff` and
//! `reviewCommentContextRecord` for `cases`, `threads` and `reviews`; `appendHandoff` and the
//! composer draft's chip links for `merges` and `findingMerges`. The inputs start from T3's
//! `pullRequestDetail.logic.test.ts`.

use kiln_protocol::composer_context::pull_request_fix::{Handoff, PullRequestContext};
use serde_json::{Value, json};

fn t3() -> Value {
    serde_json::from_str(include_str!("fixtures/pull_request_fixes.json")).unwrap()
}

fn fix_check(input: &Value, check: &Value) -> Handoff {
    let pull_request: PullRequestContext = serde_json::from_value(input.clone()).unwrap();
    pull_request.fix_check(
        check["name"].as_str().unwrap(),
        check["description"].as_str(),
    )
}

#[test]
fn a_checks_prompt_and_attachment_are_t3s() {
    for case in t3()["cases"].as_array().unwrap() {
        let handoff = fix_check(&case["input"], &case["check"]);
        assert_eq!(handoff.prompt, case["prompt"], "{}", case["name"]);
        let records: Vec<Value> = handoff.attachments.iter().map(|a| a.record()).collect();
        assert_eq!(Value::from(records), case["records"], "{}", case["name"]);
    }
}

#[test]
fn a_draft_is_extended_as_t3_extends_it() {
    let t3 = t3();
    let plain = &t3["cases"][0]["input"];
    let mut other = plain.clone();
    other["number"] = 43.into();
    other["url"] = "https://github.com/pingdotgg/t3code/pull/43".into();
    let check = |name: &str| serde_json::json!({"name": name, "description": null});
    let linux = || fix_check(plain, &check("Linux"));
    for merge in t3["merges"].as_array().unwrap() {
        let name = merge["name"].as_str().unwrap();
        let fixes = match name {
            "twice" => vec![linux(), linux()],
            "two checks" => vec![linux(), fix_check(plain, &check("macOS")), linux()],
            "another pull request" => vec![linux(), fix_check(&other, &check("Linux"))],
            _ => vec![linux()],
        };
        let draft = fixes
            .iter()
            .fold(merge["start"].as_str().unwrap().to_owned(), |draft, fix| {
                fix.add_to(&draft)
            });
        assert_eq!(draft, merge["result"], "{name}");
    }
}

fn finding(pull_request: &Value, step: &Value) -> Handoff {
    let context: PullRequestContext = serde_json::from_value(pull_request.clone()).unwrap();
    match step["kind"].as_str().unwrap() {
        "thread" => context.fix_thread(&serde_json::from_value(step["thread"].clone()).unwrap()),
        "comment" => context.fix_review(&serde_json::from_value(step["comment"].clone()).unwrap()),
        _ => fix_check(pull_request, &step["check"]),
    }
}

fn records(handoff: &Handoff) -> Vec<Value> {
    handoff.attachments.iter().map(|a| a.record()).collect()
}

#[test]
fn a_review_threads_prompt_and_attachments_are_t3s() {
    let t3 = t3();
    let plain = &t3["cases"][0];
    for case in t3["threads"].as_array().unwrap() {
        let step = json!({"kind": "thread", "thread": case["thread"]});
        let handoff = finding(&plain["input"], &step);
        assert_eq!(handoff.prompt, t3["threadPrompt"], "{}", case["name"]);
        assert_eq!(
            records(&handoff),
            [plain["records"][0].clone(), case["record"].clone()],
            "{}",
            case["name"]
        );
    }
}

#[test]
fn a_reviews_prompt_and_attachment_are_t3s() {
    for case in t3()["reviews"].as_array().unwrap() {
        let step = json!({"kind": "comment", "comment": case["comment"]});
        let handoff = finding(&case["input"], &step);
        assert_eq!(handoff.prompt, case["prompt"], "{}", case["name"]);
        assert_eq!(
            Value::from(records(&handoff)),
            case["records"],
            "{}",
            case["name"]
        );
    }
}

#[test]
fn checks_and_comments_add_up_as_t3_adds_them() {
    let t3 = t3();
    for merge in t3["findingMerges"].as_array().unwrap() {
        let order = merge["order"].as_array().unwrap().iter();
        let draft = order.fold(
            merge["start"].as_str().unwrap().to_owned(),
            |draft, step| {
                let step = &t3["findingSteps"][step.as_str().unwrap()];
                finding(&t3["cases"][0]["input"], step).add_to(&draft)
            },
        );
        assert_eq!(draft, merge["result"], "{}", merge["order"]);
    }
}

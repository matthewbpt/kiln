//! Issue wire shapes captured from a real `t3 serve` 0.1.13 (see `fixtures/issues.json`).

mod common;

use kiln_protocol::issue::{
    IssueDetail, IssueLinkedThreadsResult, IssueListResult, IssueStateCategory,
};
use kiln_protocol::orchestration::{Command, ThreadIssueLink};
use serde_json::Value;

fn fixture() -> Value {
    common::fixture("issues.json")
}

#[test]
fn a_real_issue_detail_decodes_and_re_encodes_unchanged() {
    let detail: IssueDetail = common::round_trip(&fixture()["detail"]);
    assert_eq!(detail.summary.display_key, "#46825");
    assert_eq!(detail.summary.state.category, IssueStateCategory::Open);
    assert!(detail.viewer.as_deref().is_some());
    // This repository has issue statuses; ours reads plain issues. Both decode.
    assert!(detail.states.len() > 4);
}

#[test]
fn a_real_listing_and_its_linked_threads_decode() {
    let list: IssueListResult = common::round_trip(&fixture()["list"]);
    assert_eq!(list.entries.len(), 2);
    assert_eq!(list.entries[1].summary.labels[0].name, "bug");
    assert_eq!(
        list.next_cursors
            .get("github.com pingdotgg/t3code")
            .map(String::as_str),
        Some("Y3Vyc29yOjI=")
    );
    let linked: IssueLinkedThreadsResult = common::round_trip(&fixture()["linkedThreads"]);
    assert_eq!(linked.threads[0].id.as_str(), "issues-thread");
}

#[test]
fn a_real_thread_link_and_the_commands_that_make_and_remove_it_round_trip() {
    let fixture = fixture();
    let links = fixture["threadIssues"].as_array().unwrap();
    let link: ThreadIssueLink = common::round_trip(&links[0]);
    assert_eq!(link.display_key, "#46825");
    for command in ["linkCommand", "unlinkCommand"] {
        let decoded: Command = common::round_trip(&fixture[command]);
        assert!(decoded.command_type().starts_with("thread.issue."));
    }
}

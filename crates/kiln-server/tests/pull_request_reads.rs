//! `pullRequests.detail` and `pullRequests.checks` over the real server with a scripted code
//! host: T3's shapes and errors, what is cached and for how long, and who shares a read.

mod support;

use std::sync::Arc;
use std::time::Duration;

use kiln_protocol::auth::AuthScope;
use kiln_protocol::orchestration::PullRequestState;
use kiln_protocol::pull_request::{PullRequestCheck, PullRequestCheckStatus};
use kiln_server::pull_requests::{FakeSourceControl, SourceError, fake_facts, fake_summary};
use serde_json::{Value, json};
use support::fake_provider::FakeProvider;
use support::{Harness, Rpc, init_repo, launch, ws_schema_validator};

const PR7: &str = "github.com/acme/app#7";

struct Setup {
    harness: Harness,
    rpc: Rpc,
    source: Arc<FakeSourceControl>,
    _repo: tempfile::TempDir,
}

impl Setup {
    /// A server with one project, "Demo", whose origin is `origin`.
    async fn with_origin(origin: &str) -> Setup {
        let source = Arc::new(FakeSourceControl::new());
        source.set_facts(PR7, Ok(fake_facts(7, PullRequestState::Open)));
        let harness = Harness::start_fake_with_source(&FakeProvider::new(), source.clone()).await;
        let repo = init_repo();
        let added = std::process::Command::new("git")
            .args(["remote", "add", "origin", origin])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(added.success());
        let mut rpc = harness.rpc().await;
        rpc.ok(
            "projects.mutate",
            json!({"type": "project.create", "commandId": "p", "projectId": "project-1",
                   "title": "Demo", "workspaceRoot": repo.path().display().to_string()}),
        )
        .await;
        Setup {
            harness,
            rpc,
            source,
            _repo: repo,
        }
    }

    async fn start() -> Setup {
        Self::with_origin("https://github.com/acme/app.git").await
    }

    fn reads(&self) -> usize {
        self.source.facts_calls().len()
    }

    fn advance(&self, seconds: u64) {
        let reads = self.harness.server.pull_requests().reads();
        reads.advance_clock(Duration::from_secs(seconds));
    }

    async fn failure(&mut self, method: &str, payload: Value) -> Value {
        let exit = self.rpc.call(method, payload).await.unwrap_err();
        exit["cause"][0]["error"].clone()
    }
}

fn pr(number: u64) -> Value {
    json!({"projectId": "project-1", "host": "github.com", "repository": "acme/app",
           "number": number})
}

fn check(name: &str, status: PullRequestCheckStatus) -> PullRequestCheck {
    PullRequestCheck {
        name: name.into(),
        status,
        description: None,
        url: Some(format!("https://ci.example/{name}")),
        required: Some(true),
        placeholder: None,
    }
}

fn assert_shape(def: &str, value: &Value) {
    let errors: Vec<String> = ws_schema_validator(def)
        .iter_errors(value)
        .map(|e| format!("{}: {e}", e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{errors:#?}\n{value:#}");
}

#[tokio::test]
async fn detail_answers_in_t3s_shape_and_offers_no_action() {
    let mut s = Setup::start().await;
    let detail = s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_shape("PullRequestDetail", &detail);
    assert_eq!(detail["provider"], "github");
    assert_eq!(detail["projectId"], "project-1");
    assert_eq!(detail["projectTitle"], "Demo");
    assert_eq!(detail["repository"], "acme/app");
    assert_eq!(detail["number"], 7);
    assert_eq!(detail["title"], "PR 7");
    assert_eq!(detail["headBranch"], "feature-7");
    assert_eq!(detail["mergedAt"], Value::Null);
    assert!(detail["observedAt"].as_i64().unwrap() > 0);

    // T3 reads a permission nobody reported as granted, so each is refused by name.
    assert_eq!(
        detail["viewerPermissions"],
        json!({"stackRebase": false, "actions": [], "comment": false, "resolve": false,
               "verdicts": [], "requestReviewers": false, "updateMethods": [], "labels": false,
               "editChangeRequest": false, "maintainerEdits": false})
    );
    assert_eq!(
        detail["capabilities"],
        json!({"diff": false, "comment": false, "actions": [], "mergeMethods": [],
               "deleteBranch": false, "updateMethods": [], "search": false, "reactions": false,
               "review": {"inlineComment": false, "rangeComment": false, "reply": false,
                          "resolve": false, "verdicts": []},
               "reviewers": {"request": false, "listCandidates": false, "searchCandidates": false},
               "edit": {"changeRequest": false, "comment": false, "maintainerEdits": false},
               "stacks": false, "stackActions": false, "stackAutoMerge": false, "labels": false,
               "mentions": false, "referenceSigils": [], "checksAlwaysReport": true,
               "withheldFileDiff": false})
    );
    assert_eq!(
        detail["mergeCapabilities"],
        json!({"merge": false, "squash": false, "rebase": false, "fast-forward": false})
    );
    s.harness.stop().await;
}

#[tokio::test]
async fn checks_answers_every_status_and_says_when_some_are_missing() {
    use PullRequestCheckStatus::*;
    let mut s = Setup::start().await;
    let mut facts = fake_facts(7, PullRequestState::Open);
    facts.checks = vec![
        check("broken", Failure),
        check("stopped", Cancelled),
        check("passed", Success),
        check("running", Pending),
        check("gated", ActionRequired),
        PullRequestCheck {
            placeholder: Some(true),
            required: None,
            url: None,
            ..check("More checks", ActionRequired)
        },
    ];
    s.source.set_facts(PR7, Ok(facts));
    let checks = s.rpc.ok("pullRequests.checks", pr(7)).await;
    assert_shape("PullRequestChecks", &checks);
    assert_eq!(checks["state"], "open");
    assert_eq!(
        checks["checks"][0],
        json!({"name": "broken", "status": "failure", "description": null,
               "url": "https://ci.example/broken", "required": true})
    );
    let statuses: Vec<&str> = checks["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["status"].as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        [
            "failure",
            "cancelled",
            "success",
            "pending",
            "action-required",
            "action-required"
        ]
    );
    assert_eq!(checks["checks"][5]["placeholder"], true);
    s.harness.stop().await;
}

#[tokio::test]
async fn detail_is_kept_for_a_minute_and_a_merged_one_for_ten() {
    let mut s = Setup::start().await;
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    s.advance(55);
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), 1);

    s.source
        .set_facts(PR7, Ok(fake_facts(7, PullRequestState::Merged)));
    s.advance(6);
    let merged = s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(merged["state"], "merged");
    assert_eq!(s.reads(), 2);
    s.advance(9 * 60);
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), 2);
    s.advance(61);
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), 3);
    s.harness.stop().await;
}

#[tokio::test]
async fn checks_are_kept_for_fifteen_seconds_and_come_with_a_detail_read() {
    let mut s = Setup::start().await;
    s.rpc.ok("pullRequests.checks", pr(7)).await;
    s.advance(10);
    s.rpc.ok("pullRequests.checks", pr(7)).await;
    assert_eq!(s.reads(), 1);
    s.advance(6);
    s.rpc.ok("pullRequests.checks", pr(7)).await;
    assert_eq!(s.reads(), 2);

    // A detail read carries the checks, so they aren't asked for again.
    s.advance(61);
    let detail = s.rpc.ok("pullRequests.detail", pr(7)).await;
    let checks = s.rpc.ok("pullRequests.checks", pr(7)).await;
    assert_eq!(checks["observedAt"], detail["observedAt"]);
    assert_eq!(s.reads(), 3);
    // They age from that read, while the detail is still kept.
    s.advance(16);
    s.rpc.ok("pullRequests.checks", pr(7)).await;
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), 4);
    s.harness.stop().await;
}

#[tokio::test]
async fn clients_asking_at_once_share_one_read_and_its_failure() {
    let mut s = Setup::start().await;
    let mut other = s.harness.rpc().await;
    s.source.set_facts_delay(Duration::from_millis(500));
    for method in ["pullRequests.detail", "pullRequests.checks"] {
        let before = s.reads();
        s.advance(61);
        let (one, two) = tokio::join!(s.rpc.ok(method, pr(7)), other.ok(method, pr(7)));
        assert_eq!(one, two);
        assert_eq!(s.reads(), before + 1, "{method}");
    }

    s.source
        .set_facts(PR7, Err(SourceError::Failed("boom".into())));
    s.advance(61);
    let before = s.reads();
    let (one, two) = tokio::join!(
        s.rpc.call("pullRequests.detail", pr(7)),
        other.call("pullRequests.detail", pr(7))
    );
    assert_eq!(one.unwrap_err()["cause"], two.unwrap_err()["cause"]);
    assert_eq!(s.reads(), before + 1);

    // A failure isn't kept: the next request asks again.
    s.source
        .set_facts(PR7, Ok(fake_facts(7, PullRequestState::Open)));
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    s.harness.stop().await;
}

#[tokio::test]
async fn invalidate_makes_the_next_read_ask_the_host() {
    let mut s = Setup::start().await;
    let everything = json!({});
    for payload in [json!({"reference": pr(7)}), everything] {
        s.rpc.ok("pullRequests.detail", pr(7)).await;
        s.rpc.ok("pullRequests.checks", pr(7)).await;
        let before = s.reads();
        s.rpc.ok("pullRequests.invalidate", payload).await;
        s.rpc.ok("pullRequests.detail", pr(7)).await;
        assert_eq!(s.reads(), before + 1);
        s.rpc
            .ok("pullRequests.invalidate", json!({"reference": pr(7)}))
            .await;
        s.rpc.ok("pullRequests.checks", pr(7)).await;
        assert_eq!(s.reads(), before + 2);
    }

    // Only the viewed marks of a diff were refreshed, and another pull request was.
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    let before = s.reads();
    s.rpc
        .ok(
            "pullRequests.invalidate",
            json!({"reference": pr(7), "filesViewedOnly": true}),
        )
        .await;
    s.rpc
        .ok("pullRequests.invalidate", json!({"reference": pr(8)}))
        .await;
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), before);
    s.harness.stop().await;
}

#[tokio::test]
async fn a_change_seen_by_the_refresh_sweep_clears_what_was_kept() {
    let mut s = Setup::start().await;
    s.source
        .set_summary(PR7, Ok(fake_summary(7, PullRequestState::Open)));
    let launched = s
        .rpc
        .ok("orchestration.launchThread", launch("l", "go"))
        .await;
    let thread = launched["threadId"].clone();
    s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(s.reads(), 1);
    s.rpc
        .ok(
            "orchestration.dispatchCommand",
            json!({"type": "thread.pull-request.link", "commandId": "link", "threadId": thread,
                   "host": "github.com", "repository": "acme/app", "number": 7,
                   "url": "https://github.com/acme/app/pull/7", "source": "agent"}),
        )
        .await;
    // The link gets its first snapshot, which clients take as a reason to read again.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        s.rpc.ok("pullRequests.detail", pr(7)).await;
        if s.reads() == 2 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still cached");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.harness.stop().await;
}

#[tokio::test]
async fn a_read_under_way_when_the_cache_is_cleared_is_not_kept() {
    let mut s = Setup::start().await;
    s.source.set_facts_delay(Duration::from_millis(500));
    let old = s.rpc.start("pullRequests.detail", pr(7)).await;
    while s.reads() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut facts = fake_facts(7, PullRequestState::Open);
    facts.title = "Renamed".into();
    s.source.set_facts(PR7, Ok(facts));
    s.rpc
        .ok("pullRequests.invalidate", json!({"reference": pr(7)}))
        .await;
    let fresh = s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(fresh["title"], "Renamed");
    assert_eq!(s.rpc.exit(old).await["value"]["title"], "PR 7");
    let kept = s.rpc.ok("pullRequests.detail", pr(7)).await;
    assert_eq!(kept["title"], "Renamed");
    assert_eq!(s.reads(), 2);
    s.harness.stop().await;
}

#[tokio::test]
async fn an_unusable_gh_says_what_to_set_up_and_other_failures_say_what_happened() {
    let mut s = Setup::start().await;
    for method in ["pullRequests.detail", "pullRequests.checks"] {
        let operation = method.strip_prefix("pullRequests.").unwrap();
        let cases = [
            (
                SourceError::CliMissing,
                json!({"_tag": "PullRequestUnavailableError", "reason": "cli-missing",
                       "provider": "github",
                       "requirement": "No GitHub credential: install the GitHub CLI (https://cli.github.com) and run `gh auth login`."}),
            ),
            (
                // `gh` doesn't always name the host it has no login for.
                SourceError::NotSignedIn {
                    host: "elsewhere.example".into(),
                },
                json!({"_tag": "PullRequestUnavailableError", "reason": "cli-unauthenticated",
                       "provider": "github",
                       "requirement": "No GitHub credential for github.com: run `gh auth login --hostname github.com`."}),
            ),
            (
                SourceError::NotFound,
                json!({"_tag": "PullRequestOperationError", "operation": operation,
                       "detail": "GitHub could not find the pull request, or the credential cannot see it.",
                       "reason": "not-found"}),
            ),
            (
                SourceError::RateLimited { retry_at: None },
                json!({"_tag": "PullRequestOperationError", "operation": operation,
                       "detail": "GitHub API rate limit exceeded."}),
            ),
            (
                SourceError::Failed("something odd".into()),
                json!({"_tag": "PullRequestOperationError", "operation": operation,
                       "detail": "something odd"}),
            ),
        ];
        for (answer, expected) in cases {
            s.source.set_facts(PR7, Err(answer));
            assert_eq!(s.failure(method, pr(7)).await, expected);
        }
    }
    s.harness.stop().await;
}

#[tokio::test]
async fn a_reference_is_read_through_a_project_on_its_host() {
    let mut s = Setup::start().await;
    // No host names the project's own repository, and only that one.
    let own = json!({"projectId": "project-1", "repository": "Acme/App", "number": 7});
    assert_eq!(s.rpc.ok("pullRequests.detail", own).await["title"], "PR 7");
    let error = s
        .failure(
            "pullRequests.detail",
            json!({"projectId": "project-1", "repository": "other/lib", "number": 4}),
        )
        .await;
    assert_eq!(
        error,
        json!({"_tag": "PullRequestOperationError", "operation": "resolveRepository",
               "detail": "The change request does not belong to the selected project."})
    );

    // Another repository on github.com is readable through any project.
    s.source.set_facts(
        "github.com/other/lib#4",
        Ok(fake_facts(4, PullRequestState::Open)),
    );
    let other = json!({"projectId": "project-1", "host": "GitHub.com", "repository": "other/lib",
                       "number": 4});
    let detail = s.rpc.ok("pullRequests.detail", other).await;
    assert_eq!(detail["repository"], "other/lib");
    assert_eq!(detail["projectId"], "project-1");

    let error = s
        .failure(
            "pullRequests.checks",
            json!({"projectId": "project-1", "host": "gitlab.com", "repository": "a/b",
                   "number": 1}),
        )
        .await;
    assert_eq!(
        error,
        json!({"_tag": "PullRequestUnavailableError", "reason": "provider-unsupported"})
    );
    s.harness.stop().await;
}

#[tokio::test]
async fn the_reads_need_the_orchestration_read_scope() {
    let s = Setup::start().await;
    let scopes = vec![AuthScope::TerminalOperate];
    let mut rpc = s.harness.rpc_with(Some(scopes)).await;
    for method in ["pullRequests.detail", "pullRequests.checks"] {
        let exit = rpc.call(method, pr(7)).await.unwrap_err();
        assert_eq!(
            exit["cause"][0]["error"]["requiredScope"], "orchestration:read",
            "{exit}"
        );
    }
    assert_eq!(s.reads(), 0);
    s.harness.stop().await;
}

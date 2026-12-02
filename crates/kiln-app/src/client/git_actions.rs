//! The wire side of the header's git actions: the status a folder reports, the input of
//! `git.runStackedAction`, and its progress events and toast read into model types. Checked
//! against what a real T3 server sent (`docs/reference/fixtures/ws/oracle/git-actions.json`).

use serde_json::{Value, json};

use crate::model::git_actions::{
    Cta, GitAction, GitActionResult, GitFile, GitNotice, GitPullRequest, GitStatus, RunRequest,
};

fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// A `vcs.refreshStatus` result.
pub fn status(value: &Value) -> GitStatus {
    let tree = &value["workingTree"];
    let files = tree["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some(GitFile {
                path: f.get("path")?.as_str()?.to_owned(),
                insertions: count(f, "insertions"),
                deletions: count(f, "deletions"),
            })
        })
        .collect();
    let pr = value.get("pr").filter(|pr| pr.is_object()).and_then(|pr| {
        Some(GitPullRequest {
            number: pr.get("number")?.as_u64()?,
            title: pr["title"].as_str().unwrap_or_default().to_owned(),
            url: pr["url"].as_str().unwrap_or_default().to_owned(),
            open: pr["state"] == "open",
        })
    });
    let changes = &value["branchChanges"];
    GitStatus {
        is_repo: flag(value, "isRepo"),
        has_primary_remote: flag(value, "hasPrimaryRemote"),
        is_default_ref: flag(value, "isDefaultRef"),
        branch: value["refName"].as_str().map(str::to_owned),
        files,
        insertions: count(tree, "insertions"),
        deletions: count(tree, "deletions"),
        has_upstream: flag(value, "hasUpstream"),
        ahead: count(value, "aheadCount"),
        behind: count(value, "behindCount"),
        ahead_of_default: count(value, "aheadOfDefaultCount"),
        pr,
        github: value["sourceControlProvider"]["kind"] == "github",
        changes_base: changes["baseRef"].as_str().map(str::to_owned),
        changes_insertions: count(changes, "insertions"),
        changes_deletions: count(changes, "deletions"),
    }
}

/// The `git.runStackedAction` input.
pub fn run_input(
    action_id: &str,
    cwd: &str,
    request: &RunRequest,
    thread_id: &str,
    project_id: &str,
) -> Value {
    let mut input = json!({"actionId": action_id, "cwd": cwd, "action": request.action.wire()});
    if let Some(message) = request
        .commit_message
        .as_deref()
        .filter(|m| !m.trim().is_empty())
    {
        input["commitMessage"] = json!(message);
    }
    if request.feature_branch {
        input["featureBranch"] = json!(true);
    }
    if let Some(paths) = request.file_paths.as_deref().filter(|p| !p.is_empty()) {
        input["filePaths"] = json!(paths);
    }
    input["threadId"] = json!(thread_id);
    input["projectId"] = json!(project_id);
    input
}

/// A finished action's toast (`GitRunStackedActionToast`).
fn notice(toast: &Value) -> GitNotice {
    let cta = match toast["cta"]["kind"].as_str() {
        Some("open_pr") => Cta::OpenPullRequest {
            label: toast["cta"]["label"].as_str().unwrap_or("View").to_owned(),
            url: toast["cta"]["url"].as_str().unwrap_or_default().to_owned(),
        },
        Some("run_action") => toast["cta"]["action"]["kind"]
            .as_str()
            .and_then(GitAction::from_wire)
            .map(|action| Cta::Run {
                label: toast["cta"]["label"].as_str().unwrap_or("Run").to_owned(),
                action,
            })
            .unwrap_or(Cta::None),
        _ => Cta::None,
    };
    GitNotice {
        title: toast["title"].as_str().unwrap_or("Done").to_owned(),
        description: toast["description"].as_str().map(str::to_owned),
        cta,
        failed: false,
    }
}

/// A `GitRunStackedActionResult`.
pub fn result(result: &Value) -> GitActionResult {
    let created_branch = (result["branch"]["status"] == "created")
        .then(|| result["branch"]["name"].as_str().map(str::to_owned))
        .flatten();
    GitActionResult {
        notice: notice(&result["toast"]),
        created_branch,
    }
}

/// What one progress event means to the view.
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    /// A new phase label, or a line a hook printed.
    Step {
        label: Option<String>,
        output: Option<String>,
    },
    Finished(GitActionResult),
    Failed(String),
    /// Not something the view shows.
    Ignored,
}

/// One `GitActionProgressEvent`.
pub fn progress(event: &Value) -> Progress {
    match event["kind"].as_str() {
        Some("phase_started") => Progress::Step {
            label: event["label"].as_str().map(str::to_owned),
            output: None,
        },
        Some("hook_started") => Progress::Step {
            label: event["hookName"]
                .as_str()
                .map(|name| format!("Running {name}...")),
            output: None,
        },
        Some("hook_output") => Progress::Step {
            label: None,
            output: event["text"].as_str().map(str::to_owned),
        },
        Some("action_finished") => Progress::Finished(result(&event["result"])),
        Some("action_failed") => Progress::Failed(
            event["message"]
                .as_str()
                .unwrap_or("The action failed.")
                .to_owned(),
        ),
        _ => Progress::Ignored,
    }
}

/// The words for a request that failed without an `action_failed` of its own.
pub fn failure_message(error: &kiln_client::session::RpcError) -> String {
    use kiln_client::session::RpcError as E;
    match error {
        E::Fail(value) => value["detail"]
            .as_str()
            .or(value["message"].as_str())
            .unwrap_or("The action failed.")
            .to_owned(),
        E::Die(_) => "This server could not complete the request.".to_owned(),
        E::Interrupted => "The action was interrupted.".to_owned(),
        E::Disconnected(_) => "Not connected to the server.".to_owned(),
    }
}

/// `vcs.pull` as a finished action: what the user is told.
pub fn pulled(value: &Value) -> GitActionResult {
    let branch = value["refName"].as_str().unwrap_or("the branch");
    let title = match value["status"].as_str() {
        Some("skipped_up_to_date") => "Already up to date".to_owned(),
        _ => format!("Pulled {branch}"),
    };
    GitActionResult {
        notice: GitNotice {
            title,
            description: value["upstreamRef"]
                .as_str()
                .map(|upstream| format!("from {upstream}")),
            cta: Cta::None,
            failed: false,
        },
        created_branch: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oracle() -> Value {
        serde_json::from_str(include_str!(
            "../../../../docs/reference/fixtures/ws/oracle/git-actions.json"
        ))
        .unwrap()
    }

    #[test]
    fn a_status_is_read_from_what_a_real_server_sent() {
        let oracle = oracle();
        let clean = status(&oracle["status-clean"]["frames"][0]["Ok"]);
        assert!(clean.is_repo && clean.is_default_ref && clean.has_upstream);
        assert_eq!(clean.branch.as_deref(), Some("main"));
        assert_eq!(clean.changes_base.as_deref(), Some("origin/main"));
        assert!(!clean.has_changes());

        let last = status(&oracle["status-final"]["frames"][0]["Ok"]);
        assert_eq!(last.branch.as_deref(), Some("feature/add-b"));
        assert_eq!(last.files.len(), 1);
        assert_eq!(last.files[0].path, "d.txt");
        assert_eq!(last.ahead_of_default, 2);
        assert_eq!(last.changes_insertions, 3);
        assert!(!last.is_default_ref);
        assert!(!last.github, "a local path is no GitHub");
    }

    #[test]
    fn a_github_remote_and_a_pull_request_are_read() {
        let status = status(&json!({
            "isRepo": true, "hasPrimaryRemote": true, "refName": "f",
            "sourceControlProvider": {"kind": "github", "name": "GitHub", "baseUrl": "https://github.com"},
            "workingTree": {"files": [], "insertions": 0, "deletions": 0},
            "pr": {"number": 4, "title": "T", "url": "https://github.com/a/b/pull/4",
                   "baseRef": "main", "headRef": "f", "state": "open"},
        }));
        assert!(status.github);
        let pr = status.pr.unwrap();
        assert_eq!((pr.number, pr.open), (4, true));
    }

    #[test]
    fn progress_events_are_read_in_order() {
        let oracle = oracle();
        let frames = oracle["commit-feature"]["frames"].as_array().unwrap();
        let steps: Vec<Progress> = frames.iter().map(progress).collect();
        assert_eq!(steps[0], Progress::Ignored); // action_started
        assert_eq!(
            steps[1],
            Progress::Step {
                label: Some("Preparing feature branch...".into()),
                output: None
            }
        );
        assert!(matches!(
            &steps[3],
            Progress::Step { label: None, output: Some(line) } if line.contains("Add b")
        ));
        let Progress::Finished(done) = steps.last().unwrap() else {
            panic!("{steps:?}");
        };
        assert_eq!(done.created_branch.as_deref(), Some("feature/add-b"));
        assert_eq!(done.notice.title, "Committed <SHORT>");
        assert_eq!(done.notice.description.as_deref(), Some("Add b"));
        assert_eq!(
            done.notice.cta,
            Cta::Run {
                label: "Push".into(),
                action: GitAction::Push
            }
        );
    }

    #[test]
    fn a_failure_is_its_message() {
        let oracle = oracle();
        let frames = oracle["push-detached"]["frames"].as_array().unwrap();
        assert_eq!(
            progress(frames.last().unwrap()),
            Progress::Failed(
                "Git manager failed in runStackedAction: Cannot push from detached HEAD.".into()
            )
        );
    }

    #[test]
    fn a_push_toast_offers_to_open_the_pull_request_afterwards() {
        let done = result(&json!({
            "branch": {"status": "skipped_not_requested"},
            "toast": {"title": "Created PR #3", "description": "T",
                      "cta": {"kind": "open_pr", "label": "View PR", "url": "https://x/pull/3"}},
        }));
        assert_eq!(
            done.notice.cta,
            Cta::OpenPullRequest {
                label: "View PR".into(),
                url: "https://x/pull/3".into()
            }
        );
        assert_eq!(done.created_branch, None);
    }

    #[test]
    fn the_input_names_the_thread_and_leaves_out_what_was_not_chosen() {
        let blank = RunRequest {
            commit_message: Some("  ".into()),
            ..RunRequest::plain(GitAction::Commit)
        };
        let input = run_input("a", "/w", &blank, "t", "p");
        assert_eq!(
            input,
            json!({"actionId": "a", "cwd": "/w", "action": "commit", "threadId": "t", "projectId": "p"})
        );
        let full = RunRequest {
            action: GitAction::CommitPush,
            commit_message: Some("Msg".into()),
            feature_branch: true,
            file_paths: Some(vec!["a.txt".to_owned()]),
        };
        let input = run_input("a", "/w", &full, "t", "p");
        assert_eq!(input["commitMessage"], "Msg");
        assert_eq!(input["featureBranch"], true);
        assert_eq!(input["filePaths"], json!(["a.txt"]));
    }
}

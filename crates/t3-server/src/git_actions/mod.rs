//! `git.runStackedAction`: commit, push and open a pull request in one request, as T3's
//! `GitManager.runStackedAction` does it. Wire shapes (progress events, results, toasts, errors)
//! were captured from a real T3 server: `docs/reference/fixtures/ws/oracle/git-actions.json`.
//!
//! The request is a stream of `GitActionProgressEvent`s that ends with `action_finished`; a
//! failure sends `action_failed` and then fails the stream with the typed error. A pull request
//! is opened through the [`SourceControl`] seam (never `gh` directly), and linked to the thread
//! the request names, as `created`, exactly as an agent's `gh pr create` is.
//!
//! Simplifications against T3: no private-remote publishing, push-hook approvals or fork push
//! remotes, and the commit's hook output is reported as `hook_output` without hook names.

pub mod text;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use t3_git::actions::{self, OutputStream, PushStatus};
use t3_git::repo;
use t3_protocol::auth::AuthScope;
use t3_protocol::ids::{CommandId, ProjectId, ThreadId};
use t3_protocol::orchestration::{Command, LinkSource, parse_pull_request_url};
use tokio::sync::mpsc;

use crate::orchestrator::Orchestrator;
use crate::pull_requests::{NewPullRequest, PullRequestSync, SourceControl, SourceError};
use crate::rpc::{Registry, RpcError, RpcResult};
use text::{CommitInput, PullRequestInput, TextGeneration};

const TOAST_DESCRIPTION_MAX: usize = 72;
const SHORT_SHA_LENGTH: usize = 7;
const MAX_PROGRESS_TEXT_LENGTH: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Commit,
    Push,
    CreatePr,
    CommitPush,
    CommitPushPr,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Action::Commit => "commit",
            Action::Push => "push",
            Action::CreatePr => "create_pr",
            Action::CommitPush => "commit_push",
            Action::CommitPushPr => "commit_push_pr",
        }
    }

    fn commits(self) -> bool {
        matches!(
            self,
            Action::Commit | Action::CommitPush | Action::CommitPushPr
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Input {
    action_id: String,
    cwd: String,
    action: Action,
    commit_message: Option<String>,
    feature_branch: Option<bool>,
    file_paths: Option<Vec<String>>,
    thread_id: Option<ThreadId>,
    #[allow(dead_code)]
    project_id: Option<ProjectId>,
}

/// How a pull request is named to the user: GitHub's are "PR"s; a host we cannot identify has
/// "change requests".
#[derive(Clone, Copy)]
struct Terms {
    short: &'static str,
}

impl Terms {
    fn of(host: Option<&str>) -> Terms {
        Terms {
            short: if host.is_some_and(|h| h.contains("github")) {
                "PR"
            } else {
                "change request"
            },
        }
    }
}

/// The host of a remote URL: `https://github.com/o/r.git`, `git@github.com:o/r.git`.
pub(crate) fn remote_host(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some((_, rest)) = url.split_once("://") {
        let authority = rest.split('/').next()?;
        let host = authority.rsplit('@').next()?;
        return Some(host.split(':').next()?.to_lowercase()).filter(|h| !h.is_empty());
    }
    // scp-like: `git@github.com:owner/repo.git`.
    let (before, _) = url.split_once(':')?;
    let host = before.rsplit('@').next()?;
    (!host.is_empty() && !host.contains('/')).then(|| host.to_lowercase())
}

async fn host_of(cwd: &Path) -> Option<String> {
    let remote = actions::primary_remote(cwd).await.ok().flatten()?;
    let url = actions::remote_url(cwd, &remote).await.ok().flatten()?;
    remote_host(&url)
}

// -- errors -----------------------------------------------------------------------------------

/// A failure that ends the action, in T3's error classes.
#[derive(Debug)]
pub(crate) enum ActionError {
    Manager {
        operation: &'static str,
        detail: String,
    },
    Command {
        operation: &'static str,
        detail: String,
        reason: Option<&'static str>,
    },
    Provider {
        provider: &'static str,
        operation: &'static str,
        reference: Option<String>,
        detail: String,
    },
    TextGeneration {
        operation: &'static str,
        detail: String,
    },
}

fn manager(operation: &'static str, detail: impl Into<String>) -> ActionError {
    ActionError::Manager {
        operation,
        detail: detail.into(),
    }
}

/// What a failed push says about why (`GitCommandFailureReason`).
fn push_reason(stderr: &str) -> Option<&'static str> {
    let lower = stderr.to_lowercase();
    if lower.contains("non-fast-forward") || lower.contains("fetch first") {
        Some("push_rejected_non_fast_forward")
    } else if lower.contains("authentication failed") || lower.contains("permission denied") {
        Some("authentication_failed")
    } else if lower.contains("could not resolve host")
        || lower.contains("could not read from remote")
        || lower.contains("unable to access")
    {
        Some("remote_unreachable")
    } else if lower.contains("[remote rejected]") || lower.contains("pre-receive hook declined") {
        Some("push_rejected_by_remote")
    } else {
        None
    }
}

fn git_detail(error: &t3_git::GitError) -> String {
    match error {
        t3_git::GitError::Command { stderr, args, .. } if !stderr.is_empty() => stderr.clone(),
        t3_git::GitError::Command { args, code, .. } => {
            format!("`git {args}` exited with {code:?}")
        }
        other => other.to_string(),
    }
}

fn git_error(operation: &'static str, error: t3_git::GitError) -> ActionError {
    let detail = git_detail(&error);
    ActionError::Command {
        operation,
        reason: push_reason(&detail),
        detail,
    }
}

fn source_error(operation: &'static str, reference: &str, error: &SourceError) -> ActionError {
    ActionError::Provider {
        provider: match error {
            SourceError::UnknownProvider => "unknown",
            _ => "github",
        },
        operation,
        reference: Some(reference.to_owned()),
        detail: match error {
            SourceError::UnknownProvider => {
                "No unknown source control provider is registered.".to_owned()
            }
            other => other.to_string(),
        },
    }
}

impl ActionError {
    /// The class's `message`, which `action_failed` carries.
    fn message(&self, cwd: &str) -> String {
        match self {
            ActionError::Manager { operation, detail } => {
                format!("Git manager failed in {operation}: {detail}")
            }
            ActionError::Command {
                operation,
                detail,
                reason,
            } => {
                let reason = reason.map(|r| format!(" ({r})")).unwrap_or_default();
                format!("Git command failed in {operation} ({cwd}): {detail}{reason}")
            }
            ActionError::Provider {
                provider,
                operation,
                detail,
                ..
            } => format!("Source control provider {provider} failed in {operation}: {detail}"),
            ActionError::TextGeneration { operation, detail } => {
                format!("Text generation failed in {operation}: {detail}")
            }
        }
    }

    fn into_rpc(self, cwd: &str) -> RpcError {
        RpcError::Fail(match self {
            ActionError::Manager { operation, detail } => json!({
                "_tag": "GitManagerError", "operation": operation, "cwd": cwd, "detail": detail,
            }),
            ActionError::Command {
                operation,
                detail,
                reason,
            } => {
                let mut error = json!({
                    "_tag": "GitCommandError", "operation": operation, "command": "git",
                    "cwd": cwd, "detail": detail,
                });
                if let Some(reason) = reason {
                    error["reason"] = json!(reason);
                }
                error
            }
            ActionError::Provider {
                provider,
                operation,
                reference,
                detail,
            } => {
                let mut error = json!({
                    "_tag": "SourceControlProviderError", "provider": provider,
                    "operation": operation, "cwd": cwd,
                });
                if let Some(reference) = reference {
                    error["reference"] = json!(reference);
                }
                error["detail"] = json!(detail);
                error
            }
            ActionError::TextGeneration { operation, detail } => json!({
                "_tag": "TextGenerationError", "operation": operation, "detail": detail,
            }),
        })
    }
}

// -- the runner -------------------------------------------------------------------------------

/// What an action needs from the server.
#[derive(Clone)]
pub(crate) struct Deps {
    pub source: Arc<dyn SourceControl>,
    pub text: Arc<dyn TextGeneration>,
    pub orchestrator: Orchestrator,
    pub sync: PullRequestSync,
}

/// Sends progress events, each with the request's identity in front.
struct Progress {
    base: Map<String, Value>,
    tx: mpsc::UnboundedSender<RpcResult<Value>>,
}

impl Progress {
    fn emit(&self, body: Value) {
        let mut event = self.base.clone();
        if let Value::Object(fields) = body {
            event.extend(fields);
        }
        let _ = self.tx.send(Ok(Value::Object(event)));
    }

    fn phase(&self, phase: &str, label: impl Into<String>) {
        self.emit(json!({"kind": "phase_started", "phase": phase, "label": label.into()}));
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", kept.trim_end())
}

/// `parseCustomCommitMessage`: the first line is the subject, the rest the body.
fn parse_custom_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let normalized = normalized.trim();
    let (first, rest) = normalized.split_once('\n').unwrap_or((normalized, ""));
    let subject = first.trim();
    (!subject.is_empty()).then(|| (subject.to_owned(), rest.trim().to_owned()))
}

/// `sanitizeCommitMessage`: one line of at most 72 characters, no trailing full stop.
fn sanitize_commit(subject: &str, body: &str) -> (String, String) {
    let first = subject.trim().lines().next().unwrap_or("").trim();
    let trimmed = first.trim_end_matches('.').trim();
    let mut safe: String = trimmed.chars().take(72).collect();
    safe = safe.trim_end().to_owned();
    if safe.is_empty() {
        safe = "Update project files".to_owned();
    }
    (safe, body.trim().to_owned())
}

#[derive(Clone)]
struct Suggestion {
    subject: String,
    body: String,
    branch: Option<String>,
}

struct Run<'a> {
    deps: &'a Deps,
    input: &'a Input,
    cwd: &'a Path,
    progress: &'a Progress,
    terms: Terms,
    /// The branch the action created, kept for `action_failed`.
    created_branch: Option<String>,
    phase: Option<&'static str>,
}

impl Run<'_> {
    fn file_paths(&self) -> Option<&[String]> {
        self.input.file_paths.as_deref()
    }

    /// The commit message to use: the user's, else one the text generator writes from the staged
    /// changes. `None` when there is nothing to commit.
    async fn suggestion(
        &self,
        branch: Option<&str>,
        include_branch: bool,
    ) -> Result<Option<Suggestion>, ActionError> {
        let custom = self
            .input
            .commit_message
            .as_deref()
            .and_then(parse_custom_message);
        let context =
            actions::prepare_commit_context(self.cwd, self.file_paths(), custom.is_none())
                .await
                .map_err(|e| git_error("GitVcsDriver.prepareCommitContext", e))?;
        let Some(context) = context else {
            return Ok(None);
        };
        if let Some((subject, body)) = custom {
            return Ok(Some(Suggestion {
                branch: include_branch.then(|| actions::sanitize_feature_branch_name(&subject)),
                subject,
                body,
            }));
        }
        let generated = self
            .deps
            .text
            .commit_message(&CommitInput {
                cwd: self.cwd,
                branch,
                staged_summary: &limit(&context.staged_summary, 8_000),
                staged_patch: &limit(&context.staged_patch, 50_000),
                include_branch,
            })
            .await
            .map_err(|detail| ActionError::TextGeneration {
                operation: "generateCommitMessage",
                detail,
            })?;
        let (subject, body) = sanitize_commit(&generated.subject, &generated.body);
        Ok(Some(Suggestion {
            subject,
            body,
            branch: generated.branch,
        }))
    }

    async fn feature_branch_step(
        &mut self,
        branch: Option<&str>,
    ) -> Result<(Value, Suggestion), ActionError> {
        let suggestion = self.suggestion(branch, true).await?.ok_or_else(|| {
            manager(
                "runFeatureBranchStep",
                "Cannot create a feature branch because there are no changes to commit.",
            )
        })?;
        let preferred = suggestion
            .branch
            .clone()
            .unwrap_or_else(|| actions::sanitize_feature_branch_name(&suggestion.subject));
        let existing = actions::local_branch_names(self.cwd)
            .await
            .map_err(|e| git_error("GitVcsDriver.listLocalBranchNames", e))?;
        let name = actions::resolve_auto_feature_branch_name(&existing, Some(&preferred));
        repo::create_branch(self.cwd, &name, true)
            .await
            .map_err(|e| git_error("GitVcsDriver.switchRef", e))?;
        self.created_branch = Some(name.clone());
        Ok((json!({"status": "created", "name": name}), suggestion))
    }

    async fn commit_step(
        &self,
        branch: Option<&str>,
        preset: Option<Suggestion>,
    ) -> Result<Value, ActionError> {
        let custom = self
            .input
            .commit_message
            .as_deref()
            .and_then(parse_custom_message);
        let suggestion = match preset {
            Some(suggestion) => Some(suggestion),
            None => match custom {
                Some((subject, body)) => Some(Suggestion {
                    subject,
                    body,
                    branch: None,
                }),
                None => {
                    if self
                        .input
                        .commit_message
                        .as_deref()
                        .is_none_or(|m| m.trim().is_empty())
                    {
                        self.progress
                            .phase("commit", "Generating commit message...");
                    }
                    self.suggestion(branch, false).await?
                }
            },
        };
        let Some(suggestion) = suggestion else {
            return Ok(json!({"status": "skipped_no_changes"}));
        };
        self.progress.phase("commit", "Committing...");
        let progress = self.progress;
        let sha = actions::commit(
            self.cwd,
            &suggestion.subject,
            &suggestion.body,
            self.file_paths(),
            |stream, text| {
                let text = text.trim();
                if text.is_empty() {
                    return;
                }
                let text: String = text.chars().take(MAX_PROGRESS_TEXT_LENGTH).collect();
                progress.emit(json!({
                    "kind": "hook_output", "hookName": Value::Null,
                    "stream": match stream {
                        OutputStream::Stdout => "stdout",
                        OutputStream::Stderr => "stderr",
                    },
                    "text": text.trim_end(),
                }));
            },
        )
        .await
        .map_err(|e| git_error("GitVcsDriver.commit.commit", e))?;
        Ok(match sha {
            Some(sha) => {
                json!({"status": "created", "commitSha": sha, "subject": suggestion.subject})
            }
            None => json!({"status": "skipped_no_changes"}),
        })
    }

    async fn push_step(&self, branch: Option<&str>) -> Result<Value, ActionError> {
        let outcome = actions::push_current_branch(self.cwd, branch)
            .await
            .map_err(|e| match e {
                t3_git::GitError::Invalid(detail) => ActionError::Command {
                    operation: "GitVcsDriver.pushCurrentBranch",
                    reason: None,
                    detail,
                },
                other => git_error("GitVcsDriver.pushCurrentBranch.push", other),
            })?;
        let mut result = Map::new();
        result.insert(
            "status".into(),
            json!(match outcome.status {
                PushStatus::Pushed => "pushed",
                PushStatus::SkippedUpToDate => "skipped_up_to_date",
            }),
        );
        result.insert("branch".into(), json!(outcome.branch));
        if let Some(upstream) = &outcome.upstream_branch {
            result.insert("upstreamBranch".into(), json!(upstream));
        }
        if let Some(set) = outcome.set_upstream {
            result.insert("setUpstream".into(), json!(set));
        }
        Ok(Value::Object(result))
    }

    /// The pull request step: the branch's open pull request, else a new one.
    async fn pull_request_step(&self, fallback_branch: Option<&str>) -> Result<Value, ActionError> {
        let operation = "runPrStep";
        self.progress
            .phase("pr", format!("Preparing {}...", self.terms.short));
        let status = repo::local_status(self.cwd)
            .await
            .map_err(|e| git_error("GitVcsDriver.statusDetails", e))?;
        let Some(branch) = status
            .ref_name
            .clone()
            .or(fallback_branch.map(str::to_owned))
        else {
            return Err(manager(
                operation,
                "Cannot create a pull request from detached HEAD.",
            ));
        };
        if !status.has_upstream {
            return Err(manager(
                operation,
                format!(
                    "Current branch has not been pushed. Push before creating a {}.",
                    if self.terms.short == "PR" {
                        "PR"
                    } else {
                        "change request"
                    }
                ),
            ));
        }
        let upstream = actions::upstream_of(self.cwd, &branch)
            .await
            .map_err(|e| git_error("GitVcsDriver.upstream", e))?;
        // The branch as the host knows it.
        let head_branch = upstream
            .as_ref()
            .map(|u| u.branch.clone())
            .unwrap_or_else(|| branch.clone());

        if let Some(existing) = self
            .deps
            .source
            .open_pull_request(self.cwd, &head_branch)
            .await
            .map_err(|e| source_error("findOpenPullRequest", &head_branch, &e))?
        {
            return Ok(json!({
                "status": "opened_existing", "url": existing.url, "number": existing.number,
                "baseBranch": existing.base_branch, "headBranch": existing.head_branch,
                "title": existing.title,
            }));
        }
        if status.ahead_count > 0 {
            return Err(manager(
                operation,
                format!(
                    "The branch has {} unpushed commit{}. Push before opening the PR.",
                    status.ahead_count,
                    if status.ahead_count == 1 { "" } else { "s" }
                ),
            ));
        }
        let (base_branch, base_ref) = actions::resolve_pr_base(self.cwd, &branch)
            .await
            .map_err(|e| git_error("GitVcsDriver.resolveBase", e))?;
        self.progress
            .phase("pr", format!("Generating {} content...", self.terms.short));
        let range = actions::range_context(self.cwd, &base_ref)
            .await
            .map_err(|e| git_error("GitVcsDriver.readRangeContext", e))?;
        let template = read_template(self.cwd).await;
        let generated = self
            .deps
            .text
            .pull_request(&PullRequestInput {
                cwd: self.cwd,
                base_branch: &base_branch,
                head_branch: &head_branch,
                commit_summary: &limit(&range.commit_summary, 20_000),
                diff_summary: &limit(&range.diff_summary, 20_000),
                diff_patch: &limit(&range.diff_patch, 60_000),
                template: template.as_deref(),
            })
            .await
            .map_err(|detail| ActionError::TextGeneration {
                operation: "generatePrContent",
                detail,
            })?;
        let title = generated.title.trim().to_owned();
        self.progress
            .phase("pr", format!("Creating {}...", self.terms.short));
        let created_url = self
            .deps
            .source
            .create_pull_request(
                self.cwd,
                &NewPullRequest {
                    base_branch: base_branch.clone(),
                    head_branch: head_branch.clone(),
                    title: title.clone(),
                    body: generated.body,
                    draft: false,
                },
            )
            .await
            .map_err(|e| source_error("createChangeRequest", &branch, &e))?;
        // The pull request exists now, so a failed lookup only loses its metadata.
        let found = self
            .deps
            .source
            .open_pull_request(self.cwd, &head_branch)
            .await
            .ok()
            .flatten();
        Ok(match found {
            Some(pr) => json!({
                "status": "created", "url": pr.url, "number": pr.number,
                "baseBranch": pr.base_branch, "headBranch": pr.head_branch, "title": pr.title,
            }),
            None => {
                let mut result = json!({
                    "status": "created", "baseBranch": base_branch, "headBranch": head_branch,
                    "title": title,
                });
                if let Some(key) = parse_pull_request_url(&created_url) {
                    result["url"] = json!(created_url);
                    result["number"] = json!(key.number);
                }
                result
            }
        })
    }

    async fn run(&mut self) -> Result<Value, ActionError> {
        let input = self.input;
        let initial = repo::local_status(self.cwd)
            .await
            .map_err(|e| git_error("GitVcsDriver.statusDetails", e))?;
        let wants_commit = input.action.commits();
        let wants_push = matches!(
            input.action,
            Action::Push | Action::CommitPush | Action::CommitPushPr
        ) || (input.action == Action::CreatePr
            && (!initial.has_upstream || initial.ahead_count > 0));
        let wants_pr = matches!(input.action, Action::CreatePr | Action::CommitPushPr);
        let feature_branch = input.feature_branch == Some(true);
        if feature_branch && !wants_commit {
            return Err(manager(
                "runStackedAction",
                "Feature-branch checkout is only supported for commit actions.",
            ));
        }
        let mut phases = vec![];
        if feature_branch {
            phases.push("branch");
        }
        if wants_commit {
            phases.push("commit");
        }
        if wants_push {
            phases.push("push");
        }
        if wants_pr {
            phases.push("pr");
        }
        self.progress
            .emit(json!({"kind": "action_started", "phases": phases}));

        if !feature_branch && wants_push && initial.ref_name.is_none() {
            return Err(manager(
                "runStackedAction",
                "Cannot push from detached HEAD.",
            ));
        }
        if !feature_branch && wants_pr && initial.ref_name.is_none() {
            return Err(manager(
                "runStackedAction",
                "Cannot create a pull request from detached HEAD.",
            ));
        }

        let mut branch_step = json!({"status": "skipped_not_requested"});
        let mut preset = None;
        if feature_branch {
            self.phase = Some("branch");
            self.progress.phase("branch", "Preparing feature branch...");
            let (step, suggestion) = self
                .feature_branch_step(initial.ref_name.as_deref())
                .await?;
            branch_step = step;
            preset = Some(suggestion);
        }
        let current_branch = branch_step["name"]
            .as_str()
            .map(str::to_owned)
            .or(initial.ref_name.clone());

        // A stale or missing origin/HEAD hides the default branch, so check before anything is
        // committed or pushed to it for a pull request.
        if wants_pr
            && !feature_branch
            && let Some(branch) = &initial.ref_name
        {
            self.ensure_head_is_not_base(branch, &initial).await?;
        }

        let commit = if wants_commit {
            self.phase = Some("commit");
            self.commit_step(current_branch.as_deref(), preset).await?
        } else {
            json!({"status": "skipped_not_requested"})
        };
        let push = if wants_push {
            self.phase = Some("push");
            self.progress.phase("push", "Pushing...");
            self.push_step(current_branch.as_deref()).await?
        } else {
            json!({"status": "skipped_not_requested"})
        };
        let pr = if wants_pr {
            self.phase = Some("pr");
            self.pull_request_step(current_branch.as_deref()).await?
        } else {
            json!({"status": "skipped_not_requested"})
        };

        let toast = self
            .completion_toast(&branch_step, &commit, &push, &pr)
            .await;
        let result = json!({
            "action": input.action.wire(), "branch": branch_step, "commit": commit,
            "push": push, "pr": pr, "toast": toast,
        });
        self.progress
            .emit(json!({"kind": "action_finished", "result": result.clone()}));
        Ok(result)
    }

    /// A pull request from the default branch to itself is nonsense: say so before committing.
    async fn ensure_head_is_not_base(
        &self,
        branch: &str,
        status: &repo::LocalStatus,
    ) -> Result<(), ActionError> {
        let (base, _) = actions::resolve_pr_base(self.cwd, branch)
            .await
            .map_err(|e| git_error("GitVcsDriver.resolveBase", e))?;
        let target = actions::upstream_of(self.cwd, branch)
            .await
            .ok()
            .flatten()
            .map(|u| u.branch)
            .unwrap_or_else(|| branch.to_owned());
        if base != target {
            return Ok(());
        }
        let _ = status;
        if self
            .deps
            .source
            .open_pull_request(self.cwd, &target)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(());
        }
        Err(manager(
            "runStackedAction",
            format!(
                "{base} is the base branch. Check out a feature branch to create {}.",
                if self.terms.short == "PR" {
                    "a PR"
                } else {
                    "a change request"
                }
            ),
        ))
    }

    /// `buildCompletionToast`.
    async fn completion_toast(
        &self,
        _branch: &Value,
        commit: &Value,
        push: &Value,
        pr: &Value,
    ) -> Value {
        let action = self.input.action;
        let terms = self.terms;
        let short_sha = commit["commitSha"]
            .as_str()
            .map(|sha| sha.chars().take(SHORT_SHA_LENGTH).collect::<String>());
        let describe = |text: Option<&str>| text.map(|t| truncate(t, TOAST_DESCRIPTION_MAX));

        let (title, description) =
            if matches!(pr["status"].as_str(), Some("created" | "opened_existing")) {
                let number = pr["number"]
                    .as_u64()
                    .map(|n| format!(" #{n}"))
                    .unwrap_or_default();
                let verb = if pr["status"] == "created" {
                    "Created"
                } else {
                    "Opened"
                };
                (
                    format!("{verb} {}{number}", terms.short),
                    describe(pr["title"].as_str()),
                )
            } else if push["status"] == "pushed" {
                let branch = push["upstreamBranch"].as_str().or(push["branch"].as_str());
                let sha_part = short_sha
                    .as_ref()
                    .map(|s| format!(" {s}"))
                    .unwrap_or_default();
                let branch_part = branch.map(|b| format!(" to {b}")).unwrap_or_default();
                (
                    format!("Pushed{sha_part}{branch_part}"),
                    describe(commit["subject"].as_str()),
                )
            } else if commit["status"] == "created" {
                (
                    short_sha
                        .map(|s| format!("Committed {s}"))
                        .unwrap_or_else(|| "Committed changes".to_owned()),
                    describe(commit["subject"].as_str()),
                )
            } else {
                ("Done".to_owned(), None)
            };

        // The branch as it is now, for the follow-up button.
        let final_status = if action == Action::Commit {
            None
        } else {
            repo::local_status(self.cwd).await.ok()
        };
        let on_default = final_status.as_ref().is_some_and(|s| s.is_default_ref);
        let explicit_pr_url = matches!(pr["status"].as_str(), Some("created" | "opened_existing"))
            .then(|| pr["url"].as_str().map(str::to_owned))
            .flatten();
        let pushed_alone = matches!(action, Action::Push | Action::CommitPush)
            && push["status"] == "pushed"
            && _branch["status"] != "created"
            && !on_default
            && explicit_pr_url.is_none()
            && final_status.as_ref().is_some_and(|s| s.has_upstream);
        let looked_up = if pushed_alone {
            match final_status.as_ref().and_then(|s| s.ref_name.clone()) {
                Some(branch) => {
                    let head = actions::upstream_of(self.cwd, &branch)
                        .await
                        .ok()
                        .flatten()
                        .map(|u| u.branch)
                        .unwrap_or(branch);
                    self.deps
                        .source
                        .open_pull_request(self.cwd, &head)
                        .await
                        .ok()
                        .flatten()
                        .map(|p| p.url)
                }
                None => None,
            }
        } else {
            None
        };
        let open_url = looked_up.or(explicit_pr_url);

        let cta = if action == Action::Commit && commit["status"] == "created" {
            json!({"kind": "run_action", "label": "Push", "action": {"kind": "push"}})
        } else if matches!(
            action,
            Action::Push | Action::CreatePr | Action::CommitPush | Action::CommitPushPr
        ) && let Some(url) = open_url
            && (!on_default || matches!(pr["status"].as_str(), Some("created" | "opened_existing")))
        {
            json!({"kind": "open_pr", "label": format!("View {}", terms.short), "url": url})
        } else if matches!(action, Action::Push | Action::CommitPush)
            && push["status"] == "pushed"
            && final_status.is_some()
            && !on_default
        {
            json!({"kind": "run_action", "label": format!("Create {}", terms.short),
                   "action": {"kind": "create_pr"}})
        } else {
            json!({"kind": "none"})
        };
        let mut toast = json!({"title": title});
        if let Some(description) = description {
            toast["description"] = json!(description);
        }
        toast["cta"] = cta;
        toast
    }
}

fn limit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}\n\n[truncated]")
}

/// The repository's pull request template (GitHub's conventional places).
async fn read_template(cwd: &Path) -> Option<String> {
    let root = repo::repository_root(cwd).await?;
    for name in [
        ".github/pull_request_template.md",
        ".github/PULL_REQUEST_TEMPLATE.md",
        "pull_request_template.md",
        "PULL_REQUEST_TEMPLATE.md",
        "docs/pull_request_template.md",
    ] {
        if let Ok(text) = tokio::fs::read_to_string(root.join(name)).await
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    None
}

/// Links the pull request an action made or found to the thread that asked, as `created`.
async fn link_created(deps: &Deps, input: &Input, result: &Value) {
    let Some(thread_id) = &input.thread_id else {
        return;
    };
    let pr = &result["pr"];
    if !matches!(pr["status"].as_str(), Some("created" | "opened_existing")) {
        return;
    }
    let Some(url) = pr["url"].as_str() else {
        return;
    };
    let Some(key) = parse_pull_request_url(url) else {
        return;
    };
    let command = Command::ThreadPullRequestLink {
        command_id: CommandId::new(format!(
            "server:pr-created-link:{thread_id}:{}",
            input.action_id
        )),
        thread_id: thread_id.clone(),
        host: key.host,
        repository: key.repository,
        number: key.number,
        url: url.to_owned(),
        source: LinkSource::Created,
        repository_web_url: None,
    };
    if let Err(error) = deps.orchestrator.dispatch(command).await {
        tracing::warn!(%error, "failed to link created pull request to thread");
    }
}

/// One action, as a stream of progress events that ends with the action's own outcome.
fn run_stream(deps: Deps, input: Input) -> impl futures::Stream<Item = RpcResult<Value>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut base = Map::new();
    base.insert("actionId".into(), json!(input.action_id));
    base.insert("cwd".into(), json!(input.cwd));
    base.insert("action".into(), json!(input.action.wire()));
    let task = tokio::spawn(async move {
        let cwd = PathBuf::from(&input.cwd);
        let progress = Progress {
            base,
            tx: tx.clone(),
        };
        let terms = Terms::of(host_of(&cwd).await.as_deref());
        let mut run = Run {
            deps: &deps,
            input: &input,
            cwd: &cwd,
            progress: &progress,
            terms,
            created_branch: None,
            phase: None,
        };
        match run.run().await {
            Ok(result) => {
                link_created(&deps, &input, &result).await;
                // A push moves the pull request's state; a new one needs reading.
                deps.sync.request_all();
                // Closing the sender ends the stream: success.
            }
            Err(error) => {
                let mut failed = json!({
                    "kind": "action_failed", "phase": run.phase,
                    "message": error.message(&input.cwd),
                });
                if let Some(branch) = &run.created_branch {
                    failed["createdBranch"] = json!(branch);
                }
                progress.emit(failed);
                deps.sync.request_all();
                let _ = tx.send(Err(error.into_rpc(&input.cwd)));
            }
        }
    });
    // Dropping the stream (the client let go) stops the action.
    let guard = AbortOnDrop(task);
    futures::stream::unfold((rx, guard), |(mut rx, guard)| async move {
        rx.recv().await.map(|item| (item, (rx, guard)))
    })
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(crate) fn register(registry: &mut Registry, deps: Deps) {
    registry.register_stream(
        "git.runStackedAction",
        AuthScope::SourceControlWrite,
        move |_, input: Input| run_stream(deps.clone(), input),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_hosts_are_read_from_either_url_form() {
        assert_eq!(
            remote_host("https://github.com/o/r.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            remote_host("git@github.com:o/r.git").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            remote_host("ssh://git@git.example.com:2222/o/r").as_deref(),
            Some("git.example.com")
        );
        assert_eq!(remote_host("/tmp/remote.git"), None);
    }

    #[test]
    fn a_message_is_a_subject_and_a_body() {
        assert_eq!(
            parse_custom_message("Add b\n\nA body line.\n"),
            Some(("Add b".into(), "A body line.".into()))
        );
        assert_eq!(parse_custom_message("  \n "), None);
    }

    #[test]
    fn a_generated_subject_is_one_short_line_without_a_full_stop() {
        let (subject, body) = sanitize_commit("Fix the thing.\nignored", "  body \n");
        assert_eq!(subject, "Fix the thing");
        assert_eq!(body, "body");
        assert_eq!(sanitize_commit("", "").0, "Update project files");
        assert_eq!(sanitize_commit(&"x".repeat(100), "").0.len(), 72);
    }

    #[test]
    fn a_toast_description_is_cut_with_an_ellipsis() {
        assert_eq!(truncate("short", 72), "short");
        let cut = truncate(&"y".repeat(100), 72);
        assert_eq!(cut.chars().count(), 72);
        assert!(cut.ends_with("..."));
    }

    #[test]
    fn push_failures_name_their_reason() {
        assert_eq!(
            push_reason("! [rejected] x (non-fast-forward)"),
            Some("push_rejected_non_fast_forward")
        );
        assert_eq!(
            push_reason("fatal: Authentication failed for 'https://x'"),
            Some("authentication_failed")
        );
        assert_eq!(push_reason("something else"), None);
    }
}

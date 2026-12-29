//! `vcs.*` and the branch/status streams: what mobile's branch picker, status bar and
//! new-worktree flow call. Shapes and defaults were captured from a real T3 server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{Stream, StreamExt, stream};
use kiln_git::repo::{self, ListRefs, LocalStatus, RefKind};
use kiln_protocol::auth::AuthScope;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::orchestrator::Orchestrator;
use crate::pull_requests::{OpenPullRequest, SourceControl};
use crate::rpc::{Registry, RpcError, RpcResult};

/// How often the status and branch streams look at the repository again.
const POLL: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
struct Cwd {
    cwd: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefreshInput {
    cwd: String,
    local_only: Option<bool>,
}

/// How long a branch's pull request answer is reused: the status streams poll every few
/// seconds, and the host should not be asked that often.
const PR_TTL: Duration = Duration::from_secs(30);

/// `(folder, branch)` → when it was asked, and what the host said.
type PrCache = HashMap<(String, String), (Instant, Option<OpenPullRequest>)>;

/// A branch's open pull request, asked of the host at most once per [`PR_TTL`].
#[derive(Clone)]
struct PullRequestLookup {
    source: Arc<dyn SourceControl>,
    cache: Arc<Mutex<PrCache>>,
}

impl PullRequestLookup {
    fn new(source: Arc<dyn SourceControl>) -> Self {
        Self {
            source,
            cache: Arc::default(),
        }
    }

    async fn of(&self, cwd: &str, branch: &str) -> Option<OpenPullRequest> {
        let key = (cwd.to_owned(), branch.to_owned());
        if let Some((at, answer)) = self.cache.lock().unwrap().get(&key)
            && at.elapsed() < PR_TTL
        {
            return answer.clone();
        }
        // A host that cannot answer reads as no pull request, and is asked again later.
        let answer = self
            .source
            .open_pull_request(Path::new(cwd), branch)
            .await
            .ok()
            .flatten();
        self.cache
            .lock()
            .unwrap()
            .insert(key, (Instant::now(), answer.clone()));
        answer
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListRefsInput {
    cwd: String,
    query: Option<String>,
    cursor: Option<usize>,
    ref_kind: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRefInput {
    cwd: String,
    ref_name: String,
    switch_ref: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RefInput {
    cwd: String,
    ref_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateWorktreeInput {
    cwd: String,
    ref_name: String,
    new_ref_name: Option<String>,
    base_ref_name: Option<String>,
}

#[derive(Deserialize)]
struct RemoveWorktreeInput {
    cwd: String,
    path: String,
    force: Option<bool>,
}

pub(crate) fn git_error(operation: &str, cwd: &str, error: impl std::fmt::Display) -> RpcError {
    RpcError::Fail(json!({
        "_tag": "GitCommandError", "operation": operation, "command": "git", "cwd": cwd,
        "detail": error.to_string(),
    }))
}

fn local_json(status: &LocalStatus) -> Value {
    json!({
        "isRepo": status.is_repo,
        "hasPrimaryRemote": status.has_primary_remote,
        "isDefaultRef": status.is_default_ref,
        "refName": status.ref_name,
        "hasWorkingTreeChanges": !status.files.is_empty(),
        "workingTree": {
            "rootPath": status.root_path,
            "files": status.files.iter().map(|f| json!({
                "path": f.path, "insertions": f.insertions, "deletions": f.deletions,
            })).collect::<Vec<_>>(),
            "insertions": status.insertions,
            "deletions": status.deletions,
        },
        "branchChanges": status.branch_changes.as_ref().map(|c| json!({
            "baseRef": c.base_ref, "insertions": c.insertions, "deletions": c.deletions,
        })).unwrap_or_else(|| json!({"baseRef": null, "insertions": 0, "deletions": 0})),
    })
}

fn pr_json(pr: &OpenPullRequest) -> Value {
    json!({
        "number": pr.number, "title": pr.title, "url": pr.url,
        "baseRef": pr.base_branch, "headRef": pr.head_branch, "state": "open",
    })
}

async fn remote_json(status: &LocalStatus, cwd: &str, lookup: Option<&PullRequestLookup>) -> Value {
    let pr = match (lookup, &status.ref_name) {
        (Some(lookup), Some(branch)) if status.has_primary_remote => lookup.of(cwd, branch).await,
        _ => None,
    };
    json!({
        "hasUpstream": status.has_upstream,
        "aheadCount": status.ahead_count,
        "behindCount": status.behind_count,
        "aheadOfDefaultCount": status.ahead_of_default_count,
        "pr": pr.as_ref().map(pr_json),
    })
}

async fn refs_digest(cwd: &Path) -> String {
    let page = repo::list_refs(
        cwd,
        &ListRefs {
            limit: Some(200),
            ..ListRefs::default()
        },
    )
    .await
    .unwrap_or_default();
    let mut hash = Sha256::new();
    for r in &page.refs {
        hash.update(format!("{}\n", r.name));
    }
    hex::encode(hash.finalize())[..32].to_owned()
}

/// `sourceControlProvider`, when the repository's remote is on a host we know is GitHub.
async fn provider_json(cwd: &Path) -> Option<Value> {
    let remote = kiln_git::actions::primary_remote(cwd)
        .await
        .ok()
        .flatten()?;
    let url = kiln_git::actions::remote_url(cwd, &remote)
        .await
        .ok()
        .flatten()?;
    let host = crate::git_actions::remote_host(&url)?;
    host.contains("github")
        .then(|| json!({"kind": "github", "name": "GitHub", "baseUrl": format!("https://{host}")}))
}

/// The status of one folder: what is local, what is remote.
async fn status_parts(cwd: &str, lookup: Option<&PullRequestLookup>) -> (Value, Value) {
    let status = repo::local_status(Path::new(cwd)).await.unwrap_or_default();
    let mut local = local_json(&status);
    if let Some(provider) = provider_json(Path::new(cwd)).await {
        // After `isRepo`, as T3 orders them.
        let mut ordered = serde_json::Map::new();
        for (key, value) in local.as_object().cloned().unwrap_or_default() {
            ordered.insert(key.clone(), value);
            if key == "isRepo" {
                ordered.insert("sourceControlProvider".into(), provider.clone());
            }
        }
        local = Value::Object(ordered);
    }
    (local, remote_json(&status, cwd, lookup).await)
}

/// One repository's status as a stream: a snapshot, then an update whenever it changes.
fn status_stream(cwd: String, lookup: PullRequestLookup) -> impl Stream<Item = RpcResult<Value>> {
    stream::unfold((cwd, None::<Value>), move |(cwd, last)| {
        let lookup = lookup.clone();
        async move {
            loop {
                if last.is_some() {
                    tokio::time::sleep(POLL).await;
                }
                let (local, remote) = status_parts(&cwd, Some(&lookup)).await;
                let now = json!({"local": local, "remote": remote});
                let event = match &last {
                    None => json!({"_tag": "snapshot", "local": local, "remote": remote}),
                    Some(previous) if previous == &now => continue,
                    Some(previous) if previous["local"] != now["local"] => {
                        json!({"_tag": "localUpdated", "local": local})
                    }
                    Some(_) => json!({"_tag": "remoteUpdated", "remote": remote}),
                };
                return Some((Ok(event), (cwd, Some(now))));
            }
        }
    })
}

fn branch_stream(cwd: String) -> impl Stream<Item = RpcResult<Value>> {
    stream::unfold((cwd, None::<Value>), |(cwd, last)| async move {
        loop {
            if last.is_some() {
                tokio::time::sleep(POLL).await;
            }
            let is_repo = repo::repository_root(Path::new(&cwd)).await.is_some();
            let branch = repo::current_branch(Path::new(&cwd)).await;
            let now = json!({"refName": branch, "isRepo": is_repo});
            if last.as_ref() == Some(&now) {
                continue;
            }
            return Some((Ok(now.clone()), (cwd, Some(now))));
        }
    })
}

pub(crate) fn register(
    registry: &mut Registry,
    orchestrator: &Orchestrator,
    source: Arc<dyn SourceControl>,
) {
    let lookup = PullRequestLookup::new(source);
    registry.register_unary(
        "vcs.listRefs",
        AuthScope::OrchestrationRead,
        |_, input: ListRefsInput| async move {
            let kind = match input.ref_kind.as_deref() {
                Some("local") => RefKind::Local,
                Some("remote") => RefKind::Remote,
                _ => RefKind::All,
            };
            let options = ListRefs {
                query: input.query,
                cursor: input.cursor.unwrap_or(0),
                limit: input.limit,
                kind,
            };
            let page = repo::list_refs(Path::new(&input.cwd), &options)
                .await
                .map_err(|e| git_error("GitVcsDriver.listRefs", &input.cwd, e))?;
            let refs: Vec<Value> = page
                .refs
                .iter()
                .map(|r| {
                    let mut value = json!({
                        "name": r.name, "isRemote": r.is_remote, "current": r.current,
                        "isDefault": r.is_default, "worktreePath": r.worktree_path,
                    });
                    if let Some(remote) = &r.remote_name {
                        value["remoteName"] = json!(remote);
                    }
                    if let Some(upstream) = &r.upstream_ref {
                        value["upstreamRef"] = json!(upstream);
                    }
                    value
                })
                .collect();
            let mut result = json!({
                "refs": refs, "isRepo": page.is_repo, "hasPrimaryRemote": page.has_primary_remote,
                "nextCursor": page.next_cursor, "totalCount": page.total_count,
            });
            if page.is_repo {
                result["isAtRepositoryRoot"] = json!(page.is_at_repository_root);
            }
            Ok(result)
        },
    );
    let status_lookup = lookup.clone();
    registry.register_unary(
        "vcs.refreshStatus",
        AuthScope::OrchestrationRead,
        move |_, input: RefreshInput| {
            let lookup = status_lookup.clone();
            async move {
                // A refresh asks the host afresh.
                lookup
                    .cache
                    .lock()
                    .unwrap()
                    .retain(|(folder, _), _| *folder != input.cwd);
                let (mut result, remote) = status_parts(
                    &input.cwd,
                    (input.local_only != Some(true)).then_some(&lookup),
                )
                .await;
                for (key, value) in remote.as_object().cloned().unwrap_or_default() {
                    result[key] = value;
                }
                result["refsDigest"] = json!(refs_digest(Path::new(&input.cwd)).await);
                Ok(result)
            }
        },
    );
    registry.register_unary(
        "vcs.refreshBranch",
        AuthScope::OrchestrationRead,
        |_, _: Cwd| async { Ok(Value::Null) },
    );
    registry.register_unary(
        "vcs.createRef",
        AuthScope::SourceControlWrite,
        |_, input: CreateRefInput| async move {
            let name = repo::create_branch(
                Path::new(&input.cwd),
                &input.ref_name,
                input.switch_ref == Some(true),
            )
            .await
            .map_err(|e| git_error("GitVcsDriver.createBranch", &input.cwd, e))?;
            Ok(json!({"refName": name}))
        },
    );
    registry.register_unary(
        "vcs.switchRef",
        AuthScope::SourceControlWrite,
        |_, input: RefInput| async move {
            let name = repo::switch_branch(Path::new(&input.cwd), &input.ref_name)
                .await
                .map_err(|e| git_error("GitVcsDriver.switchRef", &input.cwd, e))?;
            Ok(json!({"refName": name}))
        },
    );
    registry.register_unary(
        "vcs.init",
        AuthScope::SourceControlWrite,
        |_, input: Cwd| async move {
            repo::init_repository(Path::new(&input.cwd))
                .await
                .map_err(|e| git_error("GitVcsDriver.initRepository", &input.cwd, e))?;
            Ok(Value::Null)
        },
    );
    registry.register_unary(
        "vcs.pull",
        AuthScope::SourceControlWrite,
        |_, input: Cwd| async move {
            let pulled = repo::pull_current_branch(Path::new(&input.cwd))
                .await
                .map_err(|e| git_error("GitVcsDriver.pullCurrentBranch", &input.cwd, e))?;
            Ok(json!({
                "status": if pulled.up_to_date { "skipped_up_to_date" } else { "pulled" },
                "refName": pulled.ref_name,
                "upstreamRef": pulled.upstream_ref,
            }))
        },
    );
    let worktrees = orchestrator.inner.worktrees_dir.clone();
    let home = orchestrator.inner.home.clone();
    registry.register_unary(
        "vcs.createWorktree",
        AuthScope::SourceControlWrite,
        move |_, input: CreateWorktreeInput| {
            let worktrees = worktrees.clone();
            let home = home.clone();
            async move {
                let cwd = PathBuf::from(&input.cwd);
                let fail =
                    |e: kiln_git::GitError| git_error("GitVcsDriver.createWorktree", &input.cwd, e);
                let manager = crate::server_settings::worktree_manager(&home);
                let created = match &input.new_ref_name {
                    // A new branch off `baseRefName` (or `refName`).
                    Some(branch) => {
                        let base = input.base_ref_name.as_deref().unwrap_or(&input.ref_name);
                        kiln_git::worktree::create_worktree(kiln_git::worktree::CreateWorktree {
                            repo: &cwd,
                            base_ref: base,
                            branch: Some(branch),
                            branch_prefix: &crate::server_settings::worktree_branch_prefix(&home),
                            worktrees_dir: &worktrees,
                            start_from_origin: false,
                            manager: &manager,
                        })
                        .await
                    }
                    None => {
                        kiln_git::worktree::add_worktree_for_branch(
                            &cwd,
                            &input.ref_name,
                            &worktrees,
                            &manager,
                        )
                        .await
                    }
                }
                .map_err(fail)?;
                Ok(json!({"worktree": {
                    "path": created.path.display().to_string(), "refName": created.branch,
                }}))
            }
        },
    );
    let home = orchestrator.inner.home.clone();
    registry.register_unary(
        "vcs.removeWorktree",
        AuthScope::SourceControlWrite,
        move |_, input: RemoveWorktreeInput| {
            let manager = crate::server_settings::worktree_manager(&home);
            async move {
                kiln_git::worktree::remove_worktree(
                    Path::new(&input.cwd),
                    Path::new(&input.path),
                    input.force == Some(true),
                    &manager,
                )
                .await
                .map_err(|e| git_error("GitVcsDriver.removeWorktree", &input.cwd, e))?;
                Ok(Value::Null)
            }
        },
    );
    registry.register_stream(
        "subscribeVcsStatus",
        AuthScope::OrchestrationRead,
        move |_, input: Cwd| status_stream(input.cwd, lookup.clone()),
    );
    registry.register_stream(
        "subscribeVcsBranch",
        AuthScope::OrchestrationRead,
        |_, input: Cwd| branch_stream(input.cwd).boxed(),
    );
}

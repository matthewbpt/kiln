//! `vcs.*` and the branch/status streams: what mobile's branch picker, status bar and
//! new-worktree flow call. Shapes and defaults were captured from a real T3 server.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use t3_git::repo::{self, ListRefs, LocalStatus, RefKind};
use t3_protocol::auth::AuthScope;

use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError, RpcResult};

/// How often the status and branch streams look at the repository again.
const POLL: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
struct Cwd {
    cwd: String,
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

fn git_error(operation: &str, cwd: &str, error: impl std::fmt::Display) -> RpcError {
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
        "branchChanges": {"baseRef": null, "insertions": 0, "deletions": 0},
    })
}

fn remote_json(status: &LocalStatus) -> Value {
    json!({
        "hasUpstream": status.has_upstream,
        "aheadCount": status.ahead_count,
        "behindCount": status.behind_count,
        "aheadOfDefaultCount": 0,
        "pr": null,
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

/// One repository's status as a stream: a snapshot, then an update whenever it changes.
fn status_stream(cwd: String) -> impl Stream<Item = RpcResult<Value>> {
    stream::unfold((cwd, None::<Value>), |(cwd, last)| async move {
        loop {
            if last.is_some() {
                tokio::time::sleep(POLL).await;
            }
            let status = repo::local_status(Path::new(&cwd))
                .await
                .unwrap_or_default();
            let (local, remote) = (local_json(&status), remote_json(&status));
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

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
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
    registry.register_unary(
        "vcs.refreshStatus",
        AuthScope::OrchestrationRead,
        |_, input: Cwd| async move {
            let status = repo::local_status(Path::new(&input.cwd))
                .await
                .map_err(|e| git_error("GitVcsDriver.status", &input.cwd, e))?;
            let mut result = local_json(&status);
            for (key, value) in remote_json(&status)
                .as_object()
                .cloned()
                .unwrap_or_default()
            {
                result[key] = value;
            }
            result["refsDigest"] = json!(refs_digest(Path::new(&input.cwd)).await);
            Ok(result)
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
    registry.register_unary(
        "vcs.createWorktree",
        AuthScope::SourceControlWrite,
        move |_, input: CreateWorktreeInput| {
            let worktrees = worktrees.clone();
            async move {
                let cwd = PathBuf::from(&input.cwd);
                let fail =
                    |e: t3_git::GitError| git_error("GitVcsDriver.createWorktree", &input.cwd, e);
                let created = match &input.new_ref_name {
                    // A new branch off `baseRefName` (or `refName`).
                    Some(branch) => {
                        let base = input.base_ref_name.as_deref().unwrap_or(&input.ref_name);
                        t3_git::worktree::create_worktree(t3_git::worktree::CreateWorktree {
                            repo: &cwd,
                            base_ref: base,
                            branch: Some(branch),
                            worktrees_dir: &worktrees,
                            start_from_origin: false,
                        })
                        .await
                    }
                    None => {
                        t3_git::worktree::add_worktree_for_branch(&cwd, &input.ref_name, &worktrees)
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
    registry.register_unary(
        "vcs.removeWorktree",
        AuthScope::SourceControlWrite,
        |_, input: RemoveWorktreeInput| async move {
            t3_git::worktree::remove_worktree(
                Path::new(&input.cwd),
                Path::new(&input.path),
                input.force == Some(true),
            )
            .await
            .map_err(|e| git_error("GitVcsDriver.removeWorktree", &input.cwd, e))?;
            Ok(Value::Null)
        },
    );
    registry.register_stream(
        "subscribeVcsStatus",
        AuthScope::OrchestrationRead,
        |_, input: Cwd| status_stream(input.cwd),
    );
    registry.register_stream(
        "subscribeVcsBranch",
        AuthScope::OrchestrationRead,
        |_, input: Cwd| branch_stream(input.cwd).boxed(),
    );
}

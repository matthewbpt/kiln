//! Pull request commands: link, unlink, sync and watch (`Orchestrator.ts:5366-5720`).
//!
//! A link, an unlink, a watch and a discovery sync emit the whole updated thread as
//! `thread.pull-request-synced`. A snapshot sync emits only the one link it changed as
//! `thread.pull-request-link-updated`, and neither kind of sync moves the thread's `updatedAt`
//! (so a poll never counts as activity).

use kiln_protocol::orchestration::{
    Command, EventBody, LinkSource, LinkedPullRequest, PullRequestKey, PullRequestLink,
    PullRequestSyncExpected, PullRequestWatch, ThreadChange, ThreadRelationship, WatchLinkRequest,
    WatchUntil, legacy_key, visible_links,
};

use crate::Rejection;
use crate::ctx::{Ctx, Meta};

fn command_key(host: &str, repository: &str, number: u64) -> PullRequestKey {
    PullRequestKey {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number,
    }
    .normalized()
}

/// The legacy single link survives only while it still names a visible link.
fn keep_linked(
    linked: Option<LinkedPullRequest>,
    links: &[PullRequestLink],
) -> Option<LinkedPullRequest> {
    let linked = linked?;
    let key = legacy_key(&linked);
    visible_links(links)
        .any(|link| link.key().same_as(&key))
        .then_some(linked)
}

fn new_link(
    key: &PullRequestKey,
    url: &str,
    source: LinkSource,
    repository_web_url: Option<&str>,
    linked_at: String,
) -> PullRequestLink {
    PullRequestLink {
        host: key.host.clone(),
        repository: key.repository.clone(),
        number: key.number,
        url: url.trim().to_owned(),
        repository_web_url: repository_web_url.map(str::to_owned),
        source,
        linked_at,
        snapshot: None,
        stack: None,
        watch: None,
        ended_watch: None,
    }
}

/// `withPullRequestWatch`: sets the watch, or, when removing it, keeps the last one as the
/// ended watch so watching again does not repeat news.
fn with_watch(mut link: PullRequestLink, watch: Option<PullRequestWatch>) -> PullRequestLink {
    let previous = link.watch.take();
    let ended = link.ended_watch.take();
    match watch {
        Some(watch) => link.watch = Some(watch),
        None => link.ended_watch = previous.or(ended),
    }
    link
}

pub(super) fn link(
    ctx: &mut Ctx,
    key: PullRequestKey,
    url: &str,
    source: LinkSource,
    repository_web_url: Option<&str>,
) -> Result<(), Rejection> {
    let key = key.normalized();
    let now = ctx.now;
    let thread = &ctx.projection.thread;
    let links = thread.links();
    let existing = links.iter().find(|link| link.key().same_as(&key));
    let undismisses = existing.is_some_and(|e| e.source == LinkSource::StackDismissed)
        && !matches!(source, LinkSource::Stack | LinkSource::StackDismissed);
    let mut pull_requests = links.clone();
    if existing.is_none() || undismisses {
        let linked = match existing {
            Some(existing) => {
                let mut link = existing.clone();
                link.source = source;
                link.url = url.trim().to_owned();
                if let Some(web) = repository_web_url {
                    link.repository_web_url = Some(web.to_owned());
                }
                link
            }
            None => new_link(&key, url, source, repository_web_url, now.to_string()),
        };
        let branch = thread.branch_pull_request.clone().flatten();
        let branch_key = branch.as_ref().map(legacy_key);
        // A link hides the branch pull request, so the first one keeps it: always when the user
        // links, and for one opened here when it is in another repository.
        let keeps_branch = source == LinkSource::Manual
            || (source == LinkSource::Created
                && branch_key
                    .as_ref()
                    .is_some_and(|b| b.host != key.host || b.repository != key.repository));
        let kept_branch = match (&branch, &branch_key) {
            (Some(branch), Some(branch_key))
                if keeps_branch
                    && visible_links(&links).next().is_none()
                    && !branch_key.same_as(&key)
                    && !links.iter().any(|l| l.key().same_as(branch_key)) =>
            {
                Some(new_link(
                    branch_key,
                    &branch.url,
                    LinkSource::Manual,
                    None,
                    now.to_string(),
                ))
            }
            _ => None,
        };
        pull_requests = kept_branch
            .into_iter()
            .chain(links.iter().filter(|l| !l.key().same_as(&key)).cloned())
            .chain(std::iter::once(linked))
            .collect();
    }
    emit_thread(ctx, pull_requests, true);
    Ok(())
}

pub(super) fn unlink(ctx: &mut Ctx, key: PullRequestKey) -> Result<(), Rejection> {
    let key = key.normalized();
    let links = ctx.projection.thread.links();
    let mut pull_requests = links.clone();
    if let Some(index) = links.iter().position(|link| link.key().same_as(&key)) {
        let existing = &links[index];
        let belongs_to_stack = existing.source == LinkSource::Stack
            || existing.stack.is_some()
            || links.iter().any(|link| {
                let own = link.key().normalized();
                own.host == key.host
                    && own.repository == key.repository
                    && link
                        .stack
                        .as_ref()
                        .is_some_and(|s| s.layers.iter().any(|l| l.number == key.number))
            });
        if belongs_to_stack {
            let mut tombstone = with_watch(existing.clone(), None);
            tombstone.source = LinkSource::StackDismissed;
            pull_requests[index] = tombstone;
        } else {
            pull_requests.remove(index);
        }
    }
    emit_thread(ctx, pull_requests, true);
    Ok(())
}

/// `thread.pull-request-link.sync`: a fresh snapshot (and stack) for a link the thread has.
/// A link it no longer has produces nothing.
pub(super) fn link_sync(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadPullRequestLinkSync {
        host,
        repository,
        number,
        snapshot,
        stack,
        ..
    } = command
    else {
        unreachable!("link_sync is called for thread.pull-request-link.sync");
    };
    let key = command_key(host, repository, *number);
    let links = ctx.projection.thread.links();
    let Some(existing) = links.iter().find(|link| link.key().same_as(&key)) else {
        return Ok(());
    };
    let mut updated = existing.clone();
    updated.snapshot = Some(snapshot.clone());
    updated.stack = stack.clone();
    let meta = Meta::thread(&ctx.projection.thread);
    ctx.emit(
        meta,
        EventBody::ThreadPullRequestLinkUpdated(Box::new(updated)),
    );
    Ok(())
}

/// `thread.pull-request.sync`: the branch's pull request, as discovery read it. Refused when
/// the thread moved since the lookup read it (`expected`).
pub(super) fn sync(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadPullRequestSync {
        project_id,
        expected,
        branch_pull_request,
        linked_pull_request,
        ..
    } = command
    else {
        unreachable!("sync is called for thread.pull-request.sync");
    };
    super::thread::require_unarchived(ctx)?;
    let thread = &ctx.projection.thread;
    let PullRequestSyncExpected {
        workspace_root,
        branch,
        worktree_path,
        linked_pull_request: expected_linked,
        branch_pull_request: expected_branch,
    } = expected;
    if &thread.project_id != project_id
        || ctx.caps.workspace_root != *workspace_root
        || &thread.branch != branch
        || &thread.worktree_path != worktree_path
        || &thread.linked_pull_request.clone().flatten() != expected_linked
        || &thread.branch_pull_request.clone().flatten() != expected_branch
    {
        return Err(Rejection::Invalid(format!(
            "Thread {} changed before pull request discovery.",
            thread.id
        )));
    }
    let now = ctx.now;
    let mut next = ctx.projection.thread.clone();
    next.branch_pull_request = Some(branch_pull_request.clone());
    if let Some(replacement) = linked_pull_request {
        let old_key = thread
            .linked_pull_request
            .clone()
            .flatten()
            .map(|l| legacy_key(&l));
        let new_key = legacy_key(replacement);
        let links = thread.links();
        let existing = links.iter().find(|l| l.key().same_as(&new_key)).cloned();
        let mut pull_requests: Vec<PullRequestLink> = links
            .into_iter()
            .filter(|l| {
                !old_key.as_ref().is_some_and(|k| l.key().same_as(k)) && !l.key().same_as(&new_key)
            })
            .collect();
        pull_requests.push(PullRequestLink {
            host: new_key.host.clone(),
            repository: new_key.repository.clone(),
            number: new_key.number,
            url: replacement.url.trim().to_owned(),
            repository_web_url: existing.as_ref().and_then(|l| l.repository_web_url.clone()),
            source: LinkSource::Manual,
            linked_at: now.to_string(),
            snapshot: None,
            stack: None,
            watch: existing.as_ref().and_then(|l| l.watch.clone()),
            ended_watch: existing.and_then(|l| l.ended_watch),
        });
        next.linked_pull_request = Some(Some(replacement.clone()));
        next.pull_requests = Some(pull_requests);
    }
    // A sync is bookkeeping, not activity.
    next.updated_at = thread.updated_at;
    let meta = Meta::thread(&next);
    ctx.emit(
        meta,
        EventBody::ThreadChanged(ThreadChange::PullRequestSynced, Box::new(next)),
    );
    Ok(())
}

fn with_until(mut watch: PullRequestWatch, until: Option<WatchUntil>) -> PullRequestWatch {
    let Some(until) = until else { return watch };
    if until == watch.until.unwrap_or(WatchUntil::Checks) {
        return watch;
    }
    watch.until = (until == WatchUntil::Merged).then_some(WatchUntil::Merged);
    watch
}

/// `thread.pull-request.watch`: starts or stops a watch on a link, linking it first when asked.
/// Recording a watch is all this build does; nothing wakes the agent from it yet.
pub(super) fn watch(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadPullRequestWatch {
        host,
        repository,
        number,
        watching,
        until,
        checks_pending,
        link: link_request,
        ..
    } = command
    else {
        unreachable!("watch is called for thread.pull-request.watch");
    };
    let thread = &ctx.projection.thread;
    let id = thread.id.clone();
    if *watching {
        if thread.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent) {
            return Err(Rejection::Invalid(format!(
                "Thread {id} is a subagent; its parent thread watches pull requests."
            )));
        }
        let settled = thread.settled_override
            == Some(Some(kiln_protocol::orchestration::SettledOverride::Settled))
            || thread.settled_at.flatten().is_some();
        if settled || thread.archived_at.is_some() {
            return Err(Rejection::Invalid(format!(
                "Thread {id} is settled or archived and cannot watch pull requests."
            )));
        }
    }
    let key = command_key(host, repository, *number);
    let started_at = ctx.now.to_string();
    let linked = thread.links();
    let dismissed = linked.iter().find(|l| l.key().same_as(&key)).cloned();
    let is_visible = |l: &PullRequestLink| l.is_visible() && l.key().same_as(&key);
    let links: Vec<PullRequestLink> = match link_request {
        Some(WatchLinkRequest {
            url,
            source,
            repository_web_url,
        }) if *watching && !linked.iter().any(is_visible) => {
            let mut fresh = new_link(
                &key,
                url,
                *source,
                repository_web_url.as_deref().or(dismissed
                    .as_ref()
                    .and_then(|d| d.repository_web_url.as_deref())),
                started_at.clone(),
            );
            fresh.ended_watch = dismissed.and_then(|d| d.ended_watch);
            linked
                .iter()
                .filter(|l| !l.key().same_as(&key))
                .cloned()
                .chain(std::iter::once(fresh))
                .collect()
        }
        _ => linked.clone(),
    };
    let Some(index) = links.iter().position(is_visible) else {
        // Nothing to watch or unwatch: the command changes nothing.
        emit_thread(ctx, links, false);
        return Ok(());
    };
    let existing = &links[index];
    let watch = if !watching {
        None
    } else {
        let base = existing.watch.clone().unwrap_or_else(|| {
            let ended = existing.ended_watch.as_ref();
            PullRequestWatch {
                started_at: started_at.clone(),
                head_sha: ended.and_then(|e| e.head_sha.clone()),
                failed_checks: ended.map(|e| e.failed_checks.clone()).unwrap_or_default(),
                passed: ended.is_some_and(|e| e.passed),
                passed_checks: ended.map(|e| e.passed_checks.clone()).unwrap_or_default(),
                owed_checks: ended.and_then(|e| e.owed_checks.clone()),
                awaiting_approval: ended.and_then(|e| e.awaiting_approval.clone()),
                approval_announced: ended.and_then(|e| e.approval_announced),
                remarks_through: started_at.clone(),
                remark_ids: vec![],
                conflicting: ended.is_some_and(|e| e.conflicting),
                rebase_required: ended.and_then(|e| e.rebase_required),
                merge_queue_removal_id: None,
                wakes: 0,
                // Watching again must not repeat news the last watch told.
                awaiting_baseline: Some(
                    ended
                        .map(|e| e.awaiting_baseline)
                        .unwrap_or(Some(kiln_protocol::orchestration::AwaitingBaseline::All))
                        .unwrap_or(kiln_protocol::orchestration::AwaitingBaseline::All),
                ),
                checks_awaited_since: ended.and_then(|e| e.checks_awaited_since.clone()),
                // CI pending with no failure yet at the start may fail before the first read.
                checks_pending: match checks_pending {
                    Some(pending) => Some(*pending).filter(|p| *p),
                    None => (existing.snapshot.as_ref().is_some_and(|s| {
                        s.checks_state
                            == Some(Some(kiln_protocol::orchestration::ChecksState::Pending))
                    }) || ended.is_some_and(|e| e.checks_pending == Some(true)))
                    .then_some(true),
                },
                until: None,
            }
        });
        Some(with_until(base, *until))
    };
    let mut next_links = links;
    let updated = with_watch(next_links[index].clone(), watch);
    next_links[index] = updated;
    emit_thread(ctx, next_links, true);
    Ok(())
}

/// Emits the thread with new links as `thread.pull-request-synced`, the legacy link kept only
/// while it still names one, and `updatedAt` moved to now when `touch`.
fn emit_thread(ctx: &mut Ctx, pull_requests: Vec<PullRequestLink>, touch: bool) {
    let now = ctx.now;
    let mut next = ctx.projection.thread.clone();
    next.linked_pull_request = Some(keep_linked(
        next.linked_pull_request.clone().flatten(),
        &pull_requests,
    ));
    // A command that changed nothing is not activity (T3 returns the thread as it was).
    let changed = next.pull_requests.as_deref() != Some(pull_requests.as_slice())
        || next.linked_pull_request.clone().flatten()
            != ctx.projection.thread.linked_pull_request.clone().flatten();
    next.pull_requests = Some(pull_requests);
    if touch && changed {
        next.updated_at = now;
    }
    let meta = Meta::thread(&next);
    ctx.emit(
        meta,
        EventBody::ThreadChanged(ThreadChange::PullRequestSynced, Box::new(next)),
    );
}

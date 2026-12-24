//! Pull request commands: link, unlink, sync and watch (`Orchestrator.ts:5366-5720`).
//!
//! A link, an unlink, a watch and a discovery sync emit the whole updated thread as
//! `thread.pull-request-synced`. A snapshot sync emits only the one link it changed as
//! `thread.pull-request-link-updated`, and neither kind of sync moves the thread's `updatedAt`
//! (so a poll never counts as activity).

use kiln_protocol::orchestration::{
    Command, EventBody, LinkSource, LinkedPullRequest, MessageDispatch, PullRequestKey,
    PullRequestLink, PullRequestSnapshot, PullRequestState, PullRequestSyncExpected,
    PullRequestWatch, PullRequestWatchSyncEntry, SettledOverride, ThreadChange, ThreadRelationship,
    WatchLinkRequest, WatchUntil, legacy_key, visible_links,
};
use serde_json::{Value, json};

use crate::Rejection;
use crate::ctx::{Ctx, Meta};
use crate::decide::dispatch_message;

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
/// The watch reactor reads it from then on and wakes the agent with
/// `thread.pull-request-watch.sync`.
pub(super) fn watch(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadPullRequestWatch {
        host,
        repository,
        number,
        watching,
        until,
        checks_pending,
        expected_ended_watch,
        link: link_request,
        ..
    } = command
    else {
        unreachable!("watch is called for thread.pull-request.watch");
    };
    let thread = &ctx.projection.thread;
    let id = thread.id.clone();
    if *watching {
        if crate::is_provider_native_subagent_thread(thread) {
            return Err(Rejection::SubagentReadOnly(id));
        }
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
    // A start that looked before a stop landed must not undo it: the link stays stopped when its
    // last ended watch is not the one the caller saw.
    if *watching
        && let Some(expected) = expected_ended_watch
        && let Some(current) = linked.iter().find(|l| is_visible(l))
        && current.watch.is_none()
        && current.ended_watch.as_ref().map(|e| &e.started_at) != expected.as_ref()
    {
        emit_thread(ctx, linked, false);
        return Ok(());
    }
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

/// A merged snapshot, or one closed since the watch started, ends the watch: news read before
/// that is old (`pullRequestSnapshotEndsWatch`). A restarted watch can see a closed snapshot from
/// before the pull request reopened.
fn snapshot_ends_watch(snapshot: Option<&PullRequestSnapshot>, watch_started_at: &str) -> bool {
    let millis = |at: &str| {
        chrono::DateTime::parse_from_rfc3339(at)
            .ok()
            .map(|at| at.timestamp_millis())
    };
    snapshot.is_some_and(|snapshot| match snapshot.state {
        PullRequestState::Merged => true,
        PullRequestState::Closed => {
            matches!((millis(&snapshot.synced_at), millis(watch_started_at)), (Some(synced), Some(started)) if synced >= started)
        }
        PullRequestState::Open => false,
    })
}

/// `syncedPullRequestWatch`: the reactor's read, with the `until` the agent set (only the agent
/// sets it), and without a checks answer a push cleared while the read was in flight.
fn synced_watch(
    existing: Option<&PullRequestWatch>,
    watch: Option<&PullRequestWatch>,
    checks_pending_before: Option<bool>,
) -> Option<PullRequestWatch> {
    let until = existing.and_then(|e| e.until).unwrap_or(WatchUntil::Checks);
    let watch = with_until(watch?.clone(), Some(until));
    if checks_pending_before.is_none() || existing.and_then(|e| e.checks_pending).is_some() {
        return Some(watch);
    }
    Some(PullRequestWatch {
        checks_pending: None,
        ..watch
    })
}

/// `thread.pull-request-watch.sync`: records what the watch reactor read of one or more watched
/// pull requests and wakes the agent with `wake` (`dispatchPullRequestWatchSync`).
///
/// Refused when any watch was stopped or restarted while it was read, when a wake would reach a
/// settled, archived or provider-native subagent thread, or when one of several pull requests in
/// one wake already ended (the reactor then sends each on its own). A single pull request that
/// merged or closed since its read keeps the bookkeeping but drops the stale wake, and so does
/// every wake for a Terminal thread.
pub(super) fn watch_sync(ctx: &mut Ctx, command: &Command) -> Result<(), Rejection> {
    let Command::ThreadPullRequestWatchSync {
        command_id,
        host,
        repository,
        number,
        started_at,
        watch,
        checks_pending_before,
        ended_watch,
        others,
        wake,
        ..
    } = command
    else {
        unreachable!("watch_sync is called for thread.pull-request-watch.sync");
    };
    let primary = PullRequestWatchSyncEntry {
        host: host.clone(),
        repository: repository.clone(),
        number: *number,
        started_at: started_at.clone(),
        watch: watch.clone(),
        checks_pending_before: *checks_pending_before,
        ended_watch: ended_watch.clone(),
        includes_remarks: wake.as_ref().and_then(|w| w.includes_remarks),
    };
    let entries: Vec<PullRequestWatchSyncEntry> = std::iter::once(primary)
        .chain(others.iter().flatten().cloned())
        .collect();
    let thread = &ctx.projection.thread;
    let links = thread.links();
    let link_of = |entry: &PullRequestWatchSyncEntry| {
        let key = command_key(&entry.host, &entry.repository, entry.number);
        visible_links(&links)
            .find(|l| l.key().same_as(&key))
            .cloned()
    };
    let inactive = thread.archived_at.is_some()
        || thread.settled_override == Some(Some(SettledOverride::Settled))
        || thread.settled_at.flatten().is_some()
        || crate::is_provider_native_subagent_thread(thread);
    let monitor_wake = wake
        .as_ref()
        .is_some_and(|w| w.notification.source.get("kind") == Some(&json!("monitor")));
    let current: Vec<Option<PullRequestLink>> = entries.iter().map(link_of).collect();
    let outdated: Vec<bool> = entries
        .iter()
        .zip(&current)
        .map(|(entry, link)| {
            monitor_wake
                && entry.watch.is_some()
                && snapshot_ends_watch(
                    link.as_ref().and_then(|l| l.snapshot.as_ref()),
                    &entry.started_at,
                )
        })
        .collect();
    let moved = entries.iter().zip(&current).any(|(entry, link)| {
        link.as_ref()
            .and_then(|l| l.watch.as_ref())
            .map(|w| &w.started_at)
            != Some(&entry.started_at)
    });
    if moved || (wake.is_some() && inactive) || (entries.len() > 1 && outdated.contains(&true)) {
        return Err(Rejection::Invalid(
            "The pull request watch ended or its thread settled while it was read.".into(),
        ));
    }
    for entry in &entries {
        let Some(existing) = link_of(entry) else {
            continue;
        };
        let next = synced_watch(
            existing.watch.as_ref(),
            entry.watch.as_ref(),
            entry.checks_pending_before,
        );
        if next == existing.watch {
            continue;
        }
        let mut updated = existing;
        if next.is_none()
            && let Some(last) = &entry.ended_watch
        {
            updated.watch = Some(last.clone());
        }
        let updated = with_watch(updated, next);
        let meta = Meta::thread(&ctx.projection.thread);
        ctx.emit(
            meta,
            EventBody::ThreadPullRequestLinkUpdated(Box::new(updated)),
        );
    }
    let Some(wake) = wake else { return Ok(()) };
    // Nothing wakes a Terminal thread, so its news settles here. Refusing it would only have the
    // reactor read the same news and send it again.
    if outdated[0] || ctx.caps.terminal {
        return Ok(());
    }
    let stamps: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let key = command_key(&entry.host, &entry.repository, entry.number);
            let mut stamp = json!({
                "host": key.host,
                "repository": key.repository,
                "number": key.number,
                "watchStartedAt": entry.started_at,
                "headSha": if entry.includes_remarks == Some(true) {
                    Value::Null
                } else {
                    json!(entry.watch.as_ref().and_then(|w| w.head_sha.clone()))
                },
            });
            if entry.watch.is_none() {
                stamp["watchEnded"] = json!(true);
            }
            if entries.len() > 1
                && let Some(section) = wake.sections.as_ref().and_then(|s| s.get(index))
            {
                stamp["section"] = json!(section);
            }
            stamp
        })
        .collect();
    let mut notification = wake.notification.clone();
    if monitor_wake {
        let mut source = json!({"kind": "monitor", "pullRequest": stamps[0]});
        if stamps.len() > 1 {
            source["otherPullRequests"] = json!(stamps[1..]);
        }
        notification.source = source;
    }
    let message: MessageDispatch = serde_json::from_value(json!({
        "type": "message.dispatch",
        "commandId": command_id,
        "threadId": ctx.projection.thread.id,
        "messageId": wake.message_id,
        "text": wake.text,
        "notification": notification,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "server",
    }))
    .map_err(|error| Rejection::Invalid(error.to_string()))?;
    dispatch_message(ctx, &message)
}

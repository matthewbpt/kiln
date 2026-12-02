//! Issue commands: link and unlink (`Orchestrator.ts:5477-5500`).
//!
//! Either emits the whole updated thread as `thread.issue-synced`. A link that is already there,
//! or an unlink of one that is not, changes nothing and is not activity. Nothing refreshes a
//! link: it keeps the key, title and URL it was made with.

use kiln_protocol::ids::ProjectId;
use kiln_protocol::orchestration::{
    EventBody, IssueLinkSource, ThreadChange, ThreadIssueKey, ThreadIssueLink,
};

use crate::Rejection;
use crate::ctx::{Ctx, Meta};

/// What a `thread.issue.link` carries besides the key.
pub(super) struct LinkInput<'a> {
    pub project_id: &'a ProjectId,
    pub url: &'a str,
    pub display_key: &'a str,
    pub title: &'a str,
    pub source: IssueLinkSource,
}

pub(super) fn link(
    ctx: &mut Ctx,
    key: ThreadIssueKey,
    input: LinkInput<'_>,
) -> Result<(), Rejection> {
    let links = ctx.projection.thread.issues.clone().unwrap_or_default();
    if links.iter().any(|link| link.issue_key().same_as(&key)) {
        emit(ctx, links, false);
        return Ok(());
    }
    let mut next = links;
    next.push(ThreadIssueLink {
        tracker: key.tracker,
        host: key.host.trim().to_lowercase(),
        scope: key.scope.trim().to_owned(),
        key: key.key.trim().to_owned(),
        project_id: input.project_id.clone(),
        url: input.url.to_owned(),
        source: input.source,
        linked_at: ctx.now.to_string(),
        display_key: input.display_key.to_owned(),
        title: input.title.to_owned(),
    });
    emit(ctx, next, true);
    Ok(())
}

pub(super) fn unlink(ctx: &mut Ctx, key: ThreadIssueKey) -> Result<(), Rejection> {
    let links = ctx.projection.thread.issues.clone().unwrap_or_default();
    let remaining: Vec<ThreadIssueLink> = links
        .iter()
        .filter(|link| !link.issue_key().same_as(&key))
        .cloned()
        .collect();
    let changed = remaining.len() != links.len();
    emit(ctx, remaining, changed);
    Ok(())
}

fn emit(ctx: &mut Ctx, issues: Vec<ThreadIssueLink>, touch: bool) {
    let mut next = ctx.projection.thread.clone();
    next.issues = Some(issues);
    if touch {
        next.updated_at = ctx.now;
    }
    let meta = Meta::thread(&next);
    ctx.emit(
        meta,
        EventBody::ThreadChanged(ThreadChange::IssueSynced, Box::new(next)),
    );
}

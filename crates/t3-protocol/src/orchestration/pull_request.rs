//! A thread's pull requests (`packages/contracts/src/threadPullRequest.ts`), and the helpers
//! that read them the way `packages/source-control-core/src/shared/threadPullRequests.ts` does.
//!
//! Timestamps are `IsoDateTime` upstream (plain strings: hosts send `2026-10-01T12:02:41Z`
//! without milliseconds), so they stay `String` here.

use serde::{Deserialize, Serialize};

use crate::ids::ProjectId;
use crate::serde_util::double_option;

/// `ThreadLinkedPullRequest`: the legacy single link, and the shape of `branchPullRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPullRequest {
    pub project_id: ProjectId,
    pub repository: String,
    pub number: u64,
    pub url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChecksState {
    Passing,
    Failing,
    Pending,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mergeability {
    Mergeable,
    Conflicting,
    Unknown,
}

/// `PullRequestActor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestActor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_bot: Option<bool>,
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

/// `stack-dismissed` hides an unlinked native member and stops sync from re-adding it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LinkSource {
    Manual,
    Created,
    Agent,
    Stack,
    StackDismissed,
}

/// `ThreadPullRequestSnapshot`: what the host last said about the pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestSnapshot {
    pub state: PullRequestState,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    pub is_draft: bool,
    pub updated_at: Option<String>,
    pub synced_at: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub closed_at: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub merged_at: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub author: Option<Option<PullRequestActor>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub review_decision: Option<Option<ReviewDecision>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub checks_state: Option<Option<ChecksState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mergeability: Option<Mergeability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_required: Option<bool>,
}

impl PullRequestSnapshot {
    /// When the pull request merged or closed, whichever applies to its state.
    pub fn terminal_at(&self) -> Option<&str> {
        match self.state {
            PullRequestState::Merged => self.merged_at.as_ref().and_then(|at| at.as_deref()),
            PullRequestState::Closed => self.closed_at.as_ref().and_then(|at| at.as_deref()),
            PullRequestState::Open => None,
        }
    }

    /// Everything but `syncedAt`: whether a fresh read says anything new (`snapshotFieldsEqual`).
    pub fn same_as_read(&self, other: &PullRequestSnapshot) -> bool {
        let mut left = self.clone();
        left.synced_at = other.synced_at.clone();
        left == *other
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackLayer {
    pub number: u64,
    pub head_branch: String,
    pub state: PullRequestState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StackKind {
    Native,
}

/// `ThreadPullRequestStack`: the host's own stack; layers run bottom to top.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestStack {
    pub kind: StackKind,
    pub id: String,
    pub number: u64,
    pub url: String,
    pub base: String,
    pub layers: Vec<StackLayer>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WatchUntil {
    Checks,
    Merged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AwaitingBaseline {
    All,
    Checks,
}

/// `ThreadPullRequestWatch`: where the watch left off, so it only reports news.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestWatch {
    pub started_at: String,
    pub head_sha: Option<String>,
    pub failed_checks: Vec<String>,
    pub passed: bool,
    #[serde(default)]
    pub passed_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed_checks: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_approval: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_announced: Option<bool>,
    pub remarks_through: String,
    pub remark_ids: Vec<String>,
    pub conflicting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_required: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub merge_queue_removal_id: Option<Option<String>>,
    pub wakes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting_baseline: Option<AwaitingBaseline>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub checks_awaited_since: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<WatchUntil>,
}

/// `ThreadPullRequestKey`: a pull request's identity, `host/repository#number` once normalised.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PullRequestKey {
    pub host: String,
    pub repository: String,
    pub number: u64,
}

impl PullRequestKey {
    /// Host and repository lower-cased, as T3 compares them.
    pub fn normalized(&self) -> PullRequestKey {
        PullRequestKey {
            host: self.host.trim().to_lowercase(),
            repository: self.repository.trim().to_lowercase(),
            number: self.number,
        }
    }

    /// `host/repository#number`, the identity string.
    pub fn id(&self) -> String {
        let key = self.normalized();
        format!("{}/{}#{}", key.host, key.repository, key.number)
    }

    pub fn same_as(&self, other: &PullRequestKey) -> bool {
        self.normalized() == other.normalized()
    }
}

/// `ThreadPullRequestLink`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestLink {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub url: String,
    /// An actual browser or clone URL; older agent display URLs may be synthesized.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository_web_url: Option<String>,
    pub source: LinkSource,
    pub linked_at: String,
    pub snapshot: Option<PullRequestSnapshot>,
    pub stack: Option<PullRequestStack>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<PullRequestWatch>,
    /// Resume from the ended watch to avoid duplicate notifications.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_watch: Option<PullRequestWatch>,
}

impl PullRequestLink {
    pub fn key(&self) -> PullRequestKey {
        PullRequestKey {
            host: self.host.clone(),
            repository: self.repository.clone(),
            number: self.number,
        }
    }

    pub fn is_visible(&self) -> bool {
        self.source != LinkSource::StackDismissed
    }

    /// Not known to have ended: no snapshot yet counts as open.
    pub fn is_open(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.state == PullRequestState::Open)
    }

    pub fn state(&self) -> Option<PullRequestState> {
        self.snapshot.as_ref().map(|snapshot| snapshot.state)
    }
}

/// `visibleThreadPullRequests`: the links minus stack tombstones.
pub fn visible_links(links: &[PullRequestLink]) -> impl Iterator<Item = &PullRequestLink> {
    links.iter().filter(|link| link.is_visible())
}

/// The state the sidebar badge shows (`ThreadPullRequestBadge["state"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BadgeState {
    Open,
    Draft,
    Closed,
    Merged,
}

/// `resolveThreadPullRequestBadge`: one badge for all of a thread's links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullRequestBadge {
    pub state: BadgeState,
    pub kind: BadgeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeKind {
    /// Several links forming one chain.
    Stack { layers: usize },
    /// One link, and how many others the thread has.
    PullRequest { others: usize },
}

pub fn pull_request_badge(links: &[PullRequestLink]) -> Option<PullRequestBadge> {
    let visible: Vec<&PullRequestLink> = visible_links(links).collect();
    if visible.is_empty() {
        return None;
    }
    let all_open_drafts = visible.iter().all(|link| {
        link.snapshot
            .as_ref()
            .is_some_and(|s| s.state == PullRequestState::Open && s.is_draft)
    });
    let state = if all_open_drafts {
        BadgeState::Draft
    } else if visible.iter().any(|link| link.is_open()) {
        BadgeState::Open
    } else if visible
        .iter()
        .all(|link| link.state() == Some(PullRequestState::Merged))
    {
        BadgeState::Merged
    } else {
        BadgeState::Closed
    };
    let kind = if visible.len() > 1 && chains(links).len() == 1 {
        BadgeKind::Stack {
            layers: visible.len(),
        }
    } else {
        BadgeKind::PullRequest {
            others: visible.len() - 1,
        }
    };
    Some(PullRequestBadge { state, kind })
}

/// How a chain of pull requests is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChainKind {
    Native,
    Derived,
}

/// `ThreadPullRequestChain`: pull requests stacked on each other, bottom first.
#[derive(Clone, Debug, PartialEq)]
pub struct Chain<'a> {
    pub kind: ChainKind,
    pub layers: Vec<&'a PullRequestLink>,
    /// One per layer: 0 for the base, the parent's depth + 1 above it.
    pub depths: Vec<usize>,
}

/// `resolveThreadPullRequestChains`: native stacks first (links sharing a stack id, in the
/// stack's layer order), then chains derived from `baseBranch == other.headBranch`.
pub fn chains(links: &[PullRequestLink]) -> Vec<Chain<'_>> {
    use std::collections::{HashMap, HashSet};

    let visible: Vec<&PullRequestLink> = visible_links(links).collect();
    let mut result: Vec<Chain<'_>> = vec![];
    let mut placed: HashSet<String> = HashSet::new();

    let mut native: Vec<(String, Vec<&PullRequestLink>)> = vec![];
    for link in &visible {
        let Some(stack) = &link.stack else { continue };
        let key = link.key().normalized();
        let stack_key = format!("{}/{}#stack:{}", key.host, key.repository, stack.id);
        match native
            .iter_mut()
            .find(|(existing, _)| *existing == stack_key)
        {
            Some((_, members)) => members.push(link),
            None => native.push((stack_key, vec![link])),
        }
    }
    for (_, mut members) in native {
        // Saved snapshots can lag behind newer members of the same stack.
        let numbers: HashSet<u64> = members.iter().map(|m| m.number).collect();
        let coverage = |layers: &[StackLayer]| {
            layers
                .iter()
                .filter(|l| numbers.contains(&l.number))
                .count()
        };
        let first = members[0].stack.as_ref().expect("grouped by stack");
        let mut layers = &first.layers;
        let mut best = coverage(layers);
        for member in &members[1..] {
            let candidate = &member.stack.as_ref().expect("grouped by stack").layers;
            let candidate_coverage = coverage(candidate);
            if candidate_coverage > best
                || (candidate_coverage == best && candidate.len() > layers.len())
            {
                layers = candidate;
                best = candidate_coverage;
            }
        }
        let order: HashMap<u64, usize> = layers
            .iter()
            .enumerate()
            .map(|(index, layer)| (layer.number, index))
            .collect();
        let missing = layers.len();
        members.sort_by_key(|member| order.get(&member.number).copied().unwrap_or(missing));
        for member in &members {
            placed.insert(member.key().id());
        }
        let depths = (0..members.len()).collect();
        result.push(Chain {
            kind: ChainKind::Native,
            layers: members,
            depths,
        });
    }

    let remaining: Vec<&PullRequestLink> = visible
        .iter()
        .copied()
        .filter(|link| !placed.contains(&link.key().id()))
        .collect();
    let branch_key = |link: &PullRequestLink, branch: &str| {
        let key = link.key().normalized();
        format!("{}/{}:{}", key.host, key.repository, branch)
    };
    // A head branch two links share names no parent.
    let mut by_head: HashMap<String, Option<&PullRequestLink>> = HashMap::new();
    for link in &remaining {
        let Some(snapshot) = &link.snapshot else {
            continue;
        };
        let key = branch_key(link, &snapshot.head_branch);
        let duplicate = by_head.contains_key(&key);
        by_head.insert(key, if duplicate { None } else { Some(link) });
    }
    let parent_of = |link: &PullRequestLink| -> Option<&PullRequestLink> {
        let snapshot = link.snapshot.as_ref()?;
        let parent = (*by_head.get(&branch_key(link, &snapshot.base_branch))?)?;
        (!std::ptr::eq(parent, link)).then_some(parent)
    };
    let mut children: HashMap<String, Vec<&PullRequestLink>> = HashMap::new();
    for link in &remaining {
        if let Some(parent) = parent_of(link) {
            children.entry(parent.key().id()).or_default().push(link);
        }
    }
    for base in &remaining {
        if parent_of(base).is_some() {
            continue;
        }
        let mut layers = vec![];
        let mut depths = vec![];
        let mut pending: Vec<(&PullRequestLink, usize)> = vec![(base, 0)];
        while let Some((link, depth)) = pending.pop() {
            let key = link.key().id();
            // Two links with one identity would otherwise expand forever.
            if !placed.insert(key.clone()) {
                continue;
            }
            layers.push(link);
            depths.push(depth);
            if let Some(below) = children.get(&key) {
                for child in below.iter().rev() {
                    pending.push((child, depth + 1));
                }
            }
        }
        if !layers.is_empty() {
            result.push(Chain {
                kind: ChainKind::Derived,
                layers,
                depths,
            });
        }
    }
    for link in &remaining {
        if !placed.contains(&link.key().id()) {
            placed.insert(link.key().id());
            result.push(Chain {
                kind: ChainKind::Derived,
                layers: vec![link],
                depths: vec![0],
            });
        }
    }
    result
}

fn updated_at_ms(link: &PullRequestLink) -> i64 {
    let at = link
        .snapshot
        .as_ref()
        .and_then(|s| s.updated_at.as_deref())
        .unwrap_or(&link.linked_at);
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|at| at.timestamp_millis())
        .unwrap_or(0)
}

/// `resolveThreadCurrentPullRequestLink`: the link the header chip shows. The only open link;
/// with several open, the top of the newest chain; none open: the only chain's top, else the
/// most recently updated.
pub fn current_link<'a>(links: &'a [PullRequestLink]) -> Option<&'a PullRequestLink> {
    let visible: Vec<&PullRequestLink> = visible_links(links).collect();
    if visible.is_empty() {
        return None;
    }
    let open: Vec<&PullRequestLink> = visible.iter().copied().filter(|l| l.is_open()).collect();
    if open.len() == 1 {
        return Some(open[0]);
    }
    let all = chains(links);
    // Layers from the top: deepest first, later layers before earlier ones at a depth.
    let from_top = |chain: &Chain<'a>| -> Vec<&'a PullRequestLink> {
        let mut layers: Vec<(usize, usize, &PullRequestLink)> = chain
            .layers
            .iter()
            .enumerate()
            .map(|(index, link)| (chain.depths[index], index, *link))
            .collect();
        layers.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        layers.into_iter().map(|(_, _, link)| link).collect()
    };
    if open.len() > 1 {
        let newest = all
            .iter()
            .map(|chain| {
                from_top(chain)
                    .into_iter()
                    .filter(|l| l.is_open())
                    .collect::<Vec<_>>()
            })
            .filter(|layers| !layers.is_empty())
            .max_by_key(|layers| {
                layers
                    .iter()
                    .map(|l| {
                        chrono::DateTime::parse_from_rfc3339(&l.linked_at)
                            .map(|at| at.timestamp_millis())
                            .unwrap_or(0)
                    })
                    .max()
                    .unwrap_or(0)
            });
        return newest.and_then(|layers| layers.first().copied());
    }
    if all.len() == 1 {
        return from_top(&all[0]).first().copied();
    }
    // The first of equally recent links wins, as a strict `>` scan does.
    let mut latest = visible[0];
    for link in &visible[1..] {
        if updated_at_ms(link) > updated_at_ms(latest) {
            latest = link;
        }
    }
    Some(latest)
}

/// Parses a GitHub-shaped pull request URL: `https://<host>/<owner>/<repo>/pull/<n>`, ignoring
/// a trailing path (`/files`), query and fragment. The host and repository come back lower-cased.
pub fn parse_pull_request_url(url: &str) -> Option<PullRequestKey> {
    let url = url::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http") {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let segments: Vec<&str> = url.path_segments()?.collect();
    let [owner, repo, "pull", number, ..] = segments.as_slice() else {
        return None;
    };
    if owner.is_empty() || repo.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number: u64 = number.parse().ok().filter(|n| *n >= 1)?;
    Some(PullRequestKey {
        host,
        repository: format!("{owner}/{repo}").to_lowercase(),
        number,
    })
}

impl super::thread::AppThread {
    /// `threadPullRequestsOf`: this thread's links, the legacy single link included.
    pub fn links(&self) -> Vec<PullRequestLink> {
        thread_links(
            self.pull_requests.as_deref(),
            self.linked_pull_request.as_ref().and_then(|l| l.as_ref()),
        )
    }

    /// `applyThreadPullRequestLinkUpdate`: a link's new snapshot, stack or watch replaces the
    /// link with the same key. Nothing else about the thread moves.
    pub fn apply_pull_request_link_update(&mut self, updated: &PullRequestLink) {
        let mut links = self.links();
        let key = updated.key();
        for link in links.iter_mut().filter(|link| link.key().same_as(&key)) {
            *link = updated.clone();
        }
        self.pull_requests = Some(links);
    }
}

/// The canonical URL of a pull request: no trailing path, query or fragment.
pub fn canonical_pull_request_url(url: &str) -> String {
    match (parse_pull_request_url(url), url::Url::parse(url.trim())) {
        (Some(key), Ok(parsed)) => {
            let segments: Vec<&str> = parsed
                .path_segments()
                .map(|s| s.collect())
                .unwrap_or_default();
            // Keep the URL's own casing of owner and repository.
            format!(
                "{}://{}/{}/{}/pull/{}",
                parsed.scheme(),
                parsed.host_str().unwrap_or(&key.host),
                segments[0],
                segments[1],
                key.number
            )
        }
        _ => url.trim().to_owned(),
    }
}

/// `legacyThreadPullRequestKey`: the key of a legacy `linkedPullRequest`/`branchPullRequest`.
pub fn legacy_key(linked: &LinkedPullRequest) -> PullRequestKey {
    if let Some(parsed) = parse_pull_request_url(&linked.url)
        && parsed.number == linked.number
    {
        return parsed;
    }
    let host = url::Url::parse(&linked.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    PullRequestKey {
        host,
        repository: linked.repository.trim().to_lowercase(),
        number: linked.number,
    }
}

/// `threadPullRequestsOf`: an explicit list, else the legacy single link as a link without a
/// snapshot (an explicit empty list means it was unlinked).
pub fn thread_links(
    pull_requests: Option<&[PullRequestLink]>,
    linked: Option<&LinkedPullRequest>,
) -> Vec<PullRequestLink> {
    if let Some(links) = pull_requests {
        return links.to_vec();
    }
    linked
        .map(|linked| {
            let key = legacy_key(linked);
            PullRequestLink {
                host: key.host,
                repository: key.repository,
                number: key.number,
                url: linked.url.clone(),
                repository_web_url: None,
                source: LinkSource::Manual,
                linked_at: "1970-01-01T00:00:00.000Z".to_owned(),
                snapshot: None,
                stack: None,
                watch: None,
                ended_watch: None,
            }
        })
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(number: u64, head: &str, base: &str, state: PullRequestState) -> PullRequestLink {
        PullRequestLink {
            host: "github.com".into(),
            repository: "acme/app".into(),
            number,
            url: format!("https://github.com/acme/app/pull/{number}"),
            repository_web_url: None,
            source: LinkSource::Agent,
            linked_at: format!("2026-01-01T00:00:0{number}.000Z"),
            snapshot: Some(PullRequestSnapshot {
                state,
                title: format!("PR {number}"),
                head_branch: head.into(),
                base_branch: base.into(),
                is_draft: false,
                updated_at: Some(format!("2026-01-01T00:00:0{number}Z")),
                synced_at: "2026-01-01T00:01:00.000Z".into(),
                closed_at: None,
                merged_at: None,
                author: None,
                additions: None,
                deletions: None,
                changed_files: None,
                review_decision: None,
                checks_state: None,
                mergeability: None,
                rebase_required: None,
            }),
            stack: None,
            watch: None,
            ended_watch: None,
        }
    }

    #[test]
    fn urls_parse_to_normalised_keys_and_canonicalise() {
        let key =
            parse_pull_request_url("https://GitHub.com/Acme/App/pull/42/files?x=1#y").unwrap();
        assert_eq!(key.id(), "github.com/acme/app#42");
        assert_eq!(
            canonical_pull_request_url("https://github.com/Acme/App/pull/42/files?x=1"),
            "https://github.com/Acme/App/pull/42"
        );
        for bad in [
            "https://github.com/acme/app/issues/4",
            "https://github.com/acme/app/pull/0",
            "https://github.com/acme/app/pull/x",
            "ftp://github.com/acme/app/pull/4",
            "not a url",
        ] {
            assert_eq!(parse_pull_request_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_link_with_no_snapshot_counts_as_open_and_tombstones_are_hidden() {
        let mut unsynced = link(1, "a", "main", PullRequestState::Merged);
        unsynced.snapshot = None;
        assert!(unsynced.is_open());
        let mut dismissed = link(2, "b", "a", PullRequestState::Open);
        dismissed.source = LinkSource::StackDismissed;
        assert_eq!(pull_request_badge(&[dismissed.clone()]), None);
        let badge = pull_request_badge(&[unsynced, dismissed]).unwrap();
        assert_eq!(badge.state, BadgeState::Open);
        assert_eq!(badge.kind, BadgeKind::PullRequest { others: 0 });
    }

    #[test]
    fn the_badge_is_a_draft_only_when_every_link_is_an_open_draft() {
        let mut one = link(1, "a", "main", PullRequestState::Open);
        one.snapshot.as_mut().unwrap().is_draft = true;
        assert_eq!(
            pull_request_badge(&[one.clone()]).unwrap().state,
            BadgeState::Draft
        );
        let two = link(2, "b", "main", PullRequestState::Open);
        assert_eq!(
            pull_request_badge(&[one, two]).unwrap().state,
            BadgeState::Open
        );
    }

    #[test]
    fn merged_and_closed_mix_to_closed() {
        let merged = link(1, "a", "main", PullRequestState::Merged);
        let closed = link(2, "b", "main", PullRequestState::Closed);
        assert_eq!(
            pull_request_badge(std::slice::from_ref(&merged))
                .unwrap()
                .state,
            BadgeState::Merged
        );
        let badge = pull_request_badge(&[merged, closed]).unwrap();
        assert_eq!(badge.state, BadgeState::Closed);
        assert_eq!(badge.kind, BadgeKind::PullRequest { others: 1 });
    }

    #[test]
    fn prs_stacked_by_branch_form_one_derived_chain_and_a_stack_badge() {
        let links = vec![
            link(2, "feature-2", "feature-1", PullRequestState::Open),
            link(1, "feature-1", "main", PullRequestState::Open),
        ];
        let all = chains(&links);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].kind, ChainKind::Derived);
        let numbers: Vec<u64> = all[0].layers.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![1, 2], "bottom first");
        assert_eq!(all[0].depths, vec![0, 1]);
        assert_eq!(
            pull_request_badge(&links).unwrap().kind,
            BadgeKind::Stack { layers: 2 }
        );
        // Several open: the top of the chain is current.
        assert_eq!(current_link(&links).unwrap().number, 2);
    }

    #[test]
    fn native_stacks_follow_their_layer_order() {
        let stack = |numbers: &[u64]| PullRequestStack {
            kind: StackKind::Native,
            id: "9".into(),
            number: 3,
            url: "https://github.com/acme/app/pull/3".into(),
            base: "main".into(),
            layers: numbers
                .iter()
                .map(|n| StackLayer {
                    number: *n,
                    head_branch: format!("b{n}"),
                    state: PullRequestState::Open,
                })
                .collect(),
        };
        let mut top = link(3, "b3", "b2", PullRequestState::Open);
        top.stack = Some(stack(&[1, 2, 3]));
        let mut bottom = link(1, "b1", "main", PullRequestState::Open);
        bottom.stack = Some(stack(&[1, 2]));
        let all = [top, bottom];
        let chain = chains(&all);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].kind, ChainKind::Native);
        let numbers: Vec<u64> = chain[0].layers.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![1, 3], "ordered by the fuller layer list");
    }

    #[test]
    fn the_current_link_is_the_open_one_else_the_latest_updated() {
        let open = link(1, "a", "main", PullRequestState::Open);
        let merged = link(2, "b", "main", PullRequestState::Merged);
        assert_eq!(current_link(&[merged.clone(), open]).unwrap().number, 1);
        let closed = link(3, "c", "main", PullRequestState::Closed);
        assert_eq!(
            current_link(&[merged, closed]).unwrap().number,
            3,
            "no open link: the most recently updated"
        );
    }

    #[test]
    fn a_legacy_link_reads_as_a_link_without_a_snapshot() {
        let linked = LinkedPullRequest {
            project_id: ProjectId::new("p"),
            repository: "Acme/App".into(),
            number: 7,
            url: "https://github.com/Acme/App/pull/7".into(),
        };
        let links = thread_links(None, Some(&linked));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].key().id(), "github.com/acme/app#7");
        assert!(
            thread_links(Some(&[]), Some(&linked)).is_empty(),
            "explicit empty = unlinked"
        );
    }
}

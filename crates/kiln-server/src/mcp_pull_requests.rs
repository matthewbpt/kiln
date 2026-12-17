//! The pull request tools of `/mcp` (`link_pull_request` … `unwatch_pull_request`), after
//! `apps/server/src/mcp/toolkits/pullRequests/handlers.ts` and `PullRequestWatchService.ts`.
//!
//! Linking, unlinking and watching are commands on the thread, so they take the same path as the
//! UI's. Listing reads the thread. Failures use the orchestrator's `OrchestratorMcpFailure` shape
//! (T3 has a tagged error per case; the messages are the same).

use kiln_mcp::input::*;
use kiln_mcp::{CallerContext, McpFailure, ToolResult};
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::orchestration::{
    ChainKind, ChecksState, Command, LinkSource, PullRequestKey, PullRequestLink, PullRequestState,
    ThreadRelationship, WatchLinkRequest, WatchUntil, chains, parse_pull_request_url,
    visible_links,
};
use serde_json::{Value, json};

use crate::mcp_api::OrchestratorApi;
use crate::mcp_manage::{target_thread, within_limits};

/// Tells a delegated child how its parent learns the pull request.
const CHILD_REPORT_NEXT: &str =
    "End your reply with: PR <full URL>, head <SHA>, checks and reviews <state>.";
const PAGE: usize = 50;

/// A pull request named by a tool call, resolved.
#[derive(Clone, Debug, PartialEq)]
struct Resolved {
    key: PullRequestKey,
    url: String,
}

fn resolve(target: &PullRequestTarget, project_host: Option<&str>) -> Result<Resolved, McpFailure> {
    if let Some(url) = &target.url {
        let key = parse_pull_request_url(url).ok_or_else(|| {
            McpFailure::invalid_request(
                "This is not a recognised pull request URL. Pass repository and number instead.",
            )
        })?;
        return Ok(Resolved {
            key,
            url: url.trim().to_owned(),
        });
    }
    let (Some(repository), Some(number)) = (&target.repository, target.number) else {
        return Err(McpFailure::invalid_request(
            "Pass either url, or both repository and number.",
        ));
    };
    let repository = repository.trim().to_lowercase();
    let segments: Vec<&str> = repository.split('/').collect();
    if segments.len() != 2 || segments.iter().any(|s| s.is_empty() || s.contains(':')) {
        return Err(McpFailure::invalid_request(
            "Pass repository as owner/repo, without the host.",
        ));
    }
    let host = target
        .host
        .as_deref()
        .or(project_host)
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            McpFailure::invalid_request(
                "This thread's project has no recognised remote. Pass host or url.",
            )
        })?;
    Ok(Resolved {
        url: format!("https://{host}/{repository}/pull/{number}"),
        key: PullRequestKey {
            host,
            repository,
            number,
        },
    })
}

fn state_name(state: PullRequestState) -> &'static str {
    match state {
        PullRequestState::Open => "open",
        PullRequestState::Closed => "closed",
        PullRequestState::Merged => "merged",
    }
}

/// A total order that survives unlinking: the cursor names a position, not an index.
fn position_of(link: &PullRequestLink) -> String {
    format!(
        "{} {} {} {:010}",
        link.linked_at,
        link.key().normalized().host,
        link.repository,
        link.number
    )
}

fn group_numbers(links: &[(PullRequestKey, Option<PullRequestState>)]) -> Vec<Value> {
    let mut groups: Vec<(String, String, Vec<u64>)> = vec![];
    for (key, _) in links {
        match groups
            .iter_mut()
            .find(|(host, repository, _)| *host == key.host && *repository == key.repository)
        {
            Some((_, _, numbers)) => numbers.push(key.number),
            None => groups.push((key.host.clone(), key.repository.clone(), vec![key.number])),
        }
    }
    groups
        .into_iter()
        .map(|(host, repository, numbers)| {
            json!({"host": host, "repository": repository, "numbers": numbers})
        })
        .collect()
}

impl OrchestratorApi {
    async fn pull_request_thread(
        &self,
        caller: &CallerContext,
        asked: Option<&ThreadId>,
        writes: bool,
    ) -> Result<kiln_protocol::orchestration::ThreadProjection, McpFailure> {
        let thread_id = target_thread(caller, asked)?;
        let projection = self.projection(&thread_id).await?;
        if writes {
            within_limits(caller, &projection)?;
        }
        Ok(projection)
    }

    /// The host of the thread's project's remote (`github.com`), when it has one.
    async fn project_host(&self, project: &ProjectId) -> Option<String> {
        let root = self
            .orchestrator
            .workspace_root_of(project.as_str())
            .await
            .ok()
            .filter(|root| !root.is_empty())?;
        let identity =
            kiln_git::identity::resolve_repository_identity(&crate::workspace::expand_home(&root))
                .await?;
        identity.canonical_key.split('/').next().map(str::to_owned)
    }

    async fn dispatch_pull_request(&self, command: Command) -> Result<(), McpFailure> {
        self.orchestrator
            .dispatch(command)
            .await
            .map(|_| ())
            .map_err(|error| McpFailure::orchestration_error(error.to_string()))
    }

    pub(crate) async fn thread_pull_requests_impl(
        &self,
        caller: &CallerContext,
        call: PullRequestCall,
    ) -> ToolResult {
        match call {
            PullRequestCall::Link { thread_id, target } => {
                let thread = self
                    .pull_request_thread(caller, thread_id.as_ref(), true)
                    .await?;
                let host = self.project_host(&thread.thread.project_id).await;
                let target = resolve(&target, host.as_deref())?;
                let links = thread.thread.links();
                let linked = visible_links(&links).any(|l| l.key().same_as(&target.key));
                if !linked {
                    self.dispatch_pull_request(link_command(
                        &thread.thread.id,
                        &target,
                        LinkSource::Agent,
                    ))
                    .await?;
                }
                let mut result = identity(&target);
                result["alreadyLinked"] = json!(linked);
                if is_subagent(&thread) {
                    result["next"] = json!(CHILD_REPORT_NEXT);
                }
                Ok(result)
            }
            PullRequestCall::LinkMany { thread_id, urls } => {
                let thread = self
                    .pull_request_thread(caller, thread_id.as_ref(), true)
                    .await?;
                let mut targets: Vec<Resolved> = vec![];
                let mut invalid: Vec<String> = vec![];
                for url in urls {
                    match resolve(
                        &PullRequestTarget {
                            url: Some(url.clone()),
                            ..PullRequestTarget::default()
                        },
                        None,
                    ) {
                        Ok(target) => {
                            if !targets.iter().any(|seen| seen.key == target.key) {
                                targets.push(target);
                            }
                        }
                        Err(_) => invalid.push(url),
                    }
                }
                let links = thread.thread.links();
                let (already, fresh): (Vec<&Resolved>, Vec<&Resolved>) = targets
                    .iter()
                    .partition(|t| visible_links(&links).any(|l| l.key().same_as(&t.key)));
                for target in &fresh {
                    self.dispatch_pull_request(link_command(
                        &thread.thread.id,
                        target,
                        LinkSource::Agent,
                    ))
                    .await?;
                }
                let keyed = |list: &[&Resolved]| {
                    group_numbers(
                        &list
                            .iter()
                            .map(|t| (t.key.clone(), None))
                            .collect::<Vec<_>>(),
                    )
                };
                let mut result = json!({
                    "linked": keyed(&fresh),
                    "alreadyLinked": keyed(&already),
                    "linkedCount": targets.len(),
                });
                if !invalid.is_empty() {
                    result["invalidUrls"] = json!(invalid);
                }
                if is_subagent(&thread) {
                    result["next"] = json!(CHILD_REPORT_NEXT);
                }
                Ok(result)
            }
            PullRequestCall::Unlink { thread_id, target } => {
                let thread = self
                    .pull_request_thread(caller, thread_id.as_ref(), true)
                    .await?;
                let host = self.project_host(&thread.thread.project_id).await;
                let target = resolve(&target, host.as_deref())?;
                let links = thread.thread.links();
                let was_linked = visible_links(&links).any(|l| l.key().same_as(&target.key));
                if was_linked {
                    self.dispatch_pull_request(unlink_command(&thread.thread.id, &target.key))
                        .await?;
                }
                Ok(json!({
                    "host": target.key.host, "repository": target.key.repository,
                    "number": target.key.number, "wasLinked": was_linked,
                }))
            }
            PullRequestCall::UnlinkByState { thread_id, states } => {
                let thread = self
                    .pull_request_thread(caller, thread_id.as_ref(), true)
                    .await?;
                let links = thread.thread.links();
                let visible: Vec<&PullRequestLink> = visible_links(&links).collect();
                // A link nobody has read yet has no state, so it stays.
                let matching: Vec<(&PullRequestLink, PullRequestState)> = visible
                    .iter()
                    .filter_map(|link| link.state().map(|state| (*link, state)))
                    .filter(|(_, state)| states.iter().any(|s| filter_state(*s) == *state))
                    .collect();
                for (link, _) in &matching {
                    self.dispatch_pull_request(unlink_command(
                        &thread.thread.id,
                        &link.key().normalized(),
                    ))
                    .await?;
                }
                // Numbers grouped by repository and state keep a large batch's result small.
                let mut groups: Vec<(String, String, PullRequestState, Vec<u64>)> = vec![];
                for (link, state) in &matching {
                    let key = link.key().normalized();
                    match groups
                        .iter_mut()
                        .find(|(h, r, s, _)| *h == key.host && *r == key.repository && s == state)
                    {
                        Some((_, _, _, numbers)) => numbers.push(key.number),
                        None => groups.push((key.host, key.repository, *state, vec![key.number])),
                    }
                }
                Ok(json!({
                    "unlinked": groups.iter().map(|(host, repository, state, numbers)| json!({
                        "host": host, "repository": repository,
                        "state": state_name(*state), "numbers": numbers,
                    })).collect::<Vec<_>>(),
                    "unlinkedCount": matching.len(),
                    "remaining": visible.len() - matching.len(),
                }))
            }
            PullRequestCall::List {
                thread_id,
                states,
                cursor,
            } => {
                let thread = self
                    .pull_request_thread(caller, thread_id.as_ref(), false)
                    .await?;
                Ok(list_thread_pull_requests(
                    &thread.thread.links(),
                    cursor.as_deref(),
                    &states,
                ))
            }
            PullRequestCall::Watch {
                thread_id,
                target,
                until,
            } => {
                self.set_watching(caller, thread_id, target, true, until)
                    .await
            }
            PullRequestCall::Unwatch { thread_id, target } => {
                self.set_watching(caller, thread_id, target, false, None)
                    .await
            }
        }
    }

    /// `PullRequestWatchService.setWatching`: records the watch (linking the pull request first
    /// if needed); the watch reactor wakes the agent from it. A pull request that already ended
    /// is reported instead of watched. A start never registers after a later stop
    /// ([`crate::pull_requests::WatchCalls`]).
    async fn set_watching(
        &self,
        caller: &CallerContext,
        thread_id: Option<ThreadId>,
        target: PullRequestTarget,
        watching: bool,
        until: Option<PullRequestWatchUntil>,
    ) -> ToolResult {
        let thread = self
            .pull_request_thread(caller, thread_id.as_ref(), true)
            .await?;
        let host = self.project_host(&thread.thread.project_id).await;
        let target = resolve(&target, host.as_deref())?;
        let mut call = self.watch_calls.begin(
            format!("{}\u{0}{}", thread.thread.id, target.key.id()),
            watching,
        );
        if watching && is_subagent(&thread) {
            return Err(McpFailure::invalid_request(
                "This thread is a subagent; its parent thread watches pull requests.",
            ));
        }
        let links = thread.thread.links();
        let before = visible_links(&links)
            .find(|l| l.key().same_as(&target.key))
            .cloned();
        let was_watching = before.as_ref().is_some_and(|l| l.watch.is_some());
        let ended = |state: &str| {
            let mut result = identity(&target);
            result["watching"] = json!(false);
            result["wasWatching"] = json!(was_watching);
            result["state"] = json!(state);
            result["next"] = json!(format!(
                "This PR is already {state}, so there is nothing to watch. Report that and end your turn."
            ));
            Ok(result)
        };
        if watching && before.as_ref().and_then(|l| l.state()) == Some(PullRequestState::Merged) {
            return ended("merged");
        }
        let mut checks_pending: Option<bool> = None;
        let mut checks_state: Option<ChecksState> = None;
        if watching
            && !was_watching
            && let Some(read) = self.read_at_watch_start(&thread, &target).await
        {
            match read.state {
                PullRequestState::Merged => return ended("merged"),
                PullRequestState::Closed => return ended("closed"),
                PullRequestState::Open => {}
            }
            checks_pending = Some(read.checks_state == Some(ChecksState::Pending));
            checks_state = read.checks_state;
        }
        let watching_now = |links: &[kiln_protocol::orchestration::PullRequestLink]| {
            visible_links(links).any(|l| l.key().same_as(&target.key) && l.watch.is_some())
        };
        if watching && call.overtaken() {
            // A stop that arrived after this start already ran; it stands.
            let current = self.projection(&thread.thread.id).await?;
            let mut result = identity(&target);
            result["watching"] = json!(watching_now(&current.thread.links()));
            result["wasWatching"] = json!(was_watching);
            return Ok(result);
        }
        let expected_ended_watch = watching.then(|| {
            call.expected_ended_watch(
                before
                    .as_ref()
                    .and_then(|l| l.watch.as_ref())
                    .map(|w| w.started_at.as_str()),
                before
                    .as_ref()
                    .and_then(|l| l.ended_watch.as_ref())
                    .map(|w| w.started_at.as_str()),
            )
        });
        if !watching {
            call.stopping();
        }
        self.dispatch_pull_request(Command::ThreadPullRequestWatch {
            command_id: format!(
                "server:mcp-pr-watch:{}:{}",
                thread.thread.id,
                uuid::Uuid::new_v4()
            )
            .into(),
            thread_id: thread.thread.id.clone(),
            host: target.key.host.clone(),
            repository: target.key.repository.clone(),
            number: target.key.number,
            watching,
            until: until.map(|u| match u {
                PullRequestWatchUntil::Checks => WatchUntil::Checks,
                PullRequestWatchUntil::Merged => WatchUntil::Merged,
            }),
            checks_pending: if watching { checks_pending } else { None },
            expected_ended_watch,
            link: watching.then(|| WatchLinkRequest {
                url: target.url.clone(),
                source: LinkSource::Agent,
                repository_web_url: None,
            }),
        })
        .await?;
        let after = self.projection(&thread.thread.id).await?;
        let now_watching = watching_now(&after.thread.links());
        drop(call);
        let mut result = identity(&target);
        result["watching"] = json!(now_watching);
        result["wasWatching"] = json!(was_watching);
        if let Some(state) = checks_state {
            result["checksState"] = json!(state);
            if state == ChecksState::Passing {
                result["next"] = json!(
                    "Checks already pass on this head, so no wake will come for them. Act on that now; the watch still wakes you on later changes."
                );
            }
        }
        Ok(result)
    }

    /// One fresh read of the pull request as the watch starts; a failed read leaves the watch to
    /// the link's last sync.
    async fn read_at_watch_start(
        &self,
        thread: &kiln_protocol::orchestration::ThreadProjection,
        target: &Resolved,
    ) -> Option<crate::pull_requests::PullRequestSummary> {
        let sync = self.pull_requests.as_ref()?;
        let root = self
            .orchestrator
            .workspace_root_of(thread.thread.project_id.as_str())
            .await
            .ok()?;
        let cwd = crate::workspace::expand_home(&root);
        sync.source()
            .summary(&cwd, &target.key, &target.url)
            .await
            .ok()
    }
}

fn is_subagent(thread: &kiln_protocol::orchestration::ThreadProjection) -> bool {
    thread.thread.lineage.relationship_to_parent == Some(ThreadRelationship::Subagent)
}

fn identity(target: &Resolved) -> Value {
    json!({
        "host": target.key.host, "repository": target.key.repository,
        "number": target.key.number, "url": target.url,
    })
}

fn filter_state(state: PullRequestStateFilter) -> PullRequestState {
    match state {
        PullRequestStateFilter::Open => PullRequestState::Open,
        PullRequestStateFilter::Closed => PullRequestState::Closed,
        PullRequestStateFilter::Merged => PullRequestState::Merged,
    }
}

fn link_command(thread: &ThreadId, target: &Resolved, source: LinkSource) -> Command {
    Command::ThreadPullRequestLink {
        command_id: format!("mcp-pr-link:{thread}:{}", uuid::Uuid::new_v4()).into(),
        thread_id: thread.clone(),
        host: target.key.host.clone(),
        repository: target.key.repository.clone(),
        number: target.key.number,
        url: target.url.clone(),
        source,
        repository_web_url: None,
    }
}

fn unlink_command(thread: &ThreadId, key: &PullRequestKey) -> Command {
    Command::ThreadPullRequestUnlink {
        command_id: format!("mcp-pr-unlink:{thread}:{}", uuid::Uuid::new_v4()).into(),
        thread_id: thread.clone(),
        host: key.host.clone(),
        repository: key.repository.clone(),
        number: key.number,
    }
}

/// `listThreadPullRequests`: a page of the thread's visible links in `linkedAt` order, with the
/// stacks they form.
pub(crate) fn list_thread_pull_requests(
    links: &[PullRequestLink],
    cursor: Option<&str>,
    states: &[PullRequestStateFilter],
) -> Value {
    let all_chains = chains(links);
    let mut after: Vec<(String, &PullRequestLink)> = visible_links(links)
        // An empty list is no filter; a link nobody has read counts as open.
        .filter(|link| {
            states.is_empty()
                || states
                    .iter()
                    .any(|s| filter_state(*s) == link.state().unwrap_or(PullRequestState::Open))
        })
        .map(|link| (position_of(link), link))
        .filter(|(position, _)| cursor.is_none_or(|cursor| position.as_str() > cursor))
        .collect();
    after.sort_by(|a, b| a.0.cmp(&b.0));
    let page: Vec<&(String, &PullRequestLink)> = after.iter().take(PAGE).collect();
    let on_page: Vec<String> = page.iter().map(|(_, link)| link.key().id()).collect();
    let entry = |link: &PullRequestLink| {
        let mut stack = Value::Null;
        for chain in all_chains.iter().filter(|chain| chain.layers.len() >= 2) {
            if let Some(index) = chain
                .layers
                .iter()
                .position(|layer| layer.key().id() == link.key().id())
            {
                stack = json!({
                    "kind": chain.kind, "position": chain.depths[index] + 1, "size": chain.layers.len(),
                });
                break;
            }
        }
        let snapshot = link.snapshot.as_ref();
        json!({
            "host": link.key().normalized().host, "repository": link.repository,
            "number": link.number, "url": link.url, "source": link.source,
            "watching": link.watch.is_some(),
            "state": snapshot.map(|s| state_name(s.state)),
            "title": snapshot.map(|s| s.title.clone()),
            "headBranch": snapshot.map(|s| s.head_branch.clone()),
            "baseBranch": snapshot.map(|s| s.base_branch.clone()),
            "isDraft": snapshot.map(|s| s.is_draft),
            "stack": stack,
        })
    };
    json!({
        "pullRequests": page.iter().map(|(_, link)| entry(link)).collect::<Vec<_>>(),
        // Stacks with a pull request on this page, whole.
        "chains": all_chains.iter()
            .filter(|chain| chain.layers.iter().any(|l| on_page.contains(&l.key().id())))
            .map(|chain| json!({
                "kind": match chain.kind { ChainKind::Native => "native", ChainKind::Derived => "derived" },
                "numbers": chain.layers.iter().map(|l| l.number).collect::<Vec<_>>(),
            }))
            .collect::<Vec<_>>(),
        "nextCursor": (after.len() > page.len()).then(|| page.last().map(|(p, _)| p.clone())).flatten(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(
        url: Option<&str>,
        repository: Option<&str>,
        number: Option<u64>,
    ) -> PullRequestTarget {
        PullRequestTarget {
            url: url.map(Into::into),
            repository: repository.map(Into::into),
            number,
            host: None,
        }
    }

    #[test]
    fn a_target_is_a_url_or_a_repository_and_number() {
        let by_url = resolve(
            &target(Some("https://github.com/Acme/App/pull/7/files"), None, None),
            None,
        )
        .unwrap();
        assert_eq!(by_url.key.id(), "github.com/acme/app#7");
        assert_eq!(by_url.url, "https://github.com/Acme/App/pull/7/files");
        let by_name =
            resolve(&target(None, Some("Acme/App"), Some(7)), Some("github.com")).unwrap();
        assert_eq!(by_name.url, "https://github.com/acme/app/pull/7");
        let with_host = PullRequestTarget {
            host: Some("ghe.example.com".into()),
            ..target(None, Some("a/b"), Some(1))
        };
        assert_eq!(
            resolve(&with_host, Some("github.com")).unwrap().url,
            "https://ghe.example.com/a/b/pull/1"
        );

        let message = |t: PullRequestTarget, host| resolve(&t, host).unwrap_err().message;
        assert_eq!(
            message(
                target(Some("https://github.com/acme/app/issues/7"), None, None),
                None
            ),
            "This is not a recognised pull request URL. Pass repository and number instead."
        );
        assert_eq!(
            message(target(None, Some("acme/app"), None), None),
            "Pass either url, or both repository and number."
        );
        assert_eq!(
            message(target(None, Some("app"), Some(1)), Some("github.com")),
            "Pass repository as owner/repo, without the host."
        );
        assert_eq!(
            message(target(None, Some("acme/app"), Some(1)), None),
            "This thread's project has no recognised remote. Pass host or url."
        );
    }

    fn link(number: u64, linked_at: &str) -> PullRequestLink {
        PullRequestLink {
            host: "github.com".into(),
            repository: "acme/app".into(),
            number,
            url: format!("https://github.com/acme/app/pull/{number}"),
            repository_web_url: None,
            source: LinkSource::Agent,
            linked_at: linked_at.into(),
            snapshot: None,
            stack: None,
            watch: None,
            ended_watch: None,
        }
    }

    #[test]
    fn the_list_pages_by_position_so_unlinking_cannot_skip_later_links() {
        let links: Vec<PullRequestLink> = (1..=60)
            .map(|n| link(n, &format!("2026-01-01T00:00:{n:02}.000Z")))
            .collect();
        let first = list_thread_pull_requests(&links, None, &[]);
        assert_eq!(first["pullRequests"].as_array().unwrap().len(), 50);
        let cursor = first["nextCursor"].as_str().unwrap().to_owned();
        // The first ten are unlinked meanwhile; the second page still starts where it should.
        let rest = &links[10..];
        let second = list_thread_pull_requests(rest, Some(&cursor), &[]);
        let numbers: Vec<u64> = second["pullRequests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["number"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, (51..=60).collect::<Vec<_>>());
        assert_eq!(second["nextCursor"], Value::Null);
    }

    #[test]
    fn a_link_nobody_read_is_open_and_an_empty_filter_is_no_filter() {
        let mut merged = link(1, "2026-01-01T00:00:01.000Z");
        merged.snapshot = Some(kiln_protocol::orchestration::PullRequestSnapshot {
            state: PullRequestState::Merged,
            title: "T".into(),
            head_branch: "a".into(),
            base_branch: "main".into(),
            is_draft: false,
            updated_at: None,
            synced_at: "2026-01-01T00:00:00.000Z".into(),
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
        });
        let unread = link(2, "2026-01-01T00:00:02.000Z");
        let links = [merged, unread];
        let open = list_thread_pull_requests(&links, None, &[PullRequestStateFilter::Open]);
        assert_eq!(open["pullRequests"].as_array().unwrap().len(), 1);
        assert_eq!(open["pullRequests"][0]["number"], 2);
        assert_eq!(open["pullRequests"][0]["state"], Value::Null);
        let all = list_thread_pull_requests(&links, None, &[]);
        assert_eq!(all["pullRequests"].as_array().unwrap().len(), 2);
        assert_eq!(all["pullRequests"][0]["state"], "merged");
        assert_eq!(all["pullRequests"][0]["title"], "T");
    }

    #[test]
    fn stacked_pull_requests_list_their_position_and_chain() {
        let mut bottom = link(1, "2026-01-01T00:00:01.000Z");
        let mut top = link(2, "2026-01-01T00:00:02.000Z");
        for (l, head, base) in [(&mut bottom, "b1", "main"), (&mut top, "b2", "b1")] {
            l.snapshot = Some(kiln_protocol::orchestration::PullRequestSnapshot {
                state: PullRequestState::Open,
                title: "T".into(),
                head_branch: head.into(),
                base_branch: base.into(),
                is_draft: false,
                updated_at: None,
                synced_at: "2026-01-01T00:00:00.000Z".into(),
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
            });
        }
        let listed = list_thread_pull_requests(&[top, bottom], None, &[]);
        assert_eq!(
            listed["chains"],
            json!([{"kind": "derived", "numbers": [1, 2]}])
        );
        let stacks: Vec<Value> = listed["pullRequests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["stack"].clone())
            .collect();
        assert_eq!(
            stacks[0],
            json!({"kind": "derived", "position": 1, "size": 2})
        );
        assert_eq!(
            stacks[1],
            json!({"kind": "derived", "position": 2, "size": 2})
        );
    }
}

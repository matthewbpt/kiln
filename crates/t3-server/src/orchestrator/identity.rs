//! Repository identity of project folders (`ProjectEnrichmentService` in the TS server).
//!
//! Identity is derived from a folder's git remotes and never stored in the event log: shells are
//! enriched on the way out, so clients on different machines can group checkouts of one repository.
//! Lookups are cached (git is spawned per root), and a folder that is not a repository, or has no
//! usable remote, reads as `null`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures::{StreamExt as _, stream};
use serde_json::Value;
use t3_protocol::orchestration::ProjectShell;

use super::Orchestrator;

/// A found identity stays good for a while; a miss is retried sooner (a remote may be added).
const FOUND_TTL: Duration = Duration::from_secs(60);
const MISSING_TTL: Duration = Duration::from_secs(10);
/// A folder whose git hangs (a dead network mount) reads as having no identity.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How many folders are looked up at once (each runs a few git processes).
const CONCURRENCY: usize = 8;
/// Entries kept; older ones are dropped past this.
const MAX_ENTRIES: usize = 512;

#[derive(Default)]
pub(crate) struct IdentityCache {
    entries: Mutex<HashMap<String, (Instant, Option<Value>)>>,
}

impl IdentityCache {
    fn get(&self, root: &str) -> Option<Option<Value>> {
        let entries = self.entries.lock().unwrap();
        let (at, identity) = entries.get(root)?;
        let ttl = if identity.is_some() {
            FOUND_TTL
        } else {
            MISSING_TTL
        };
        (at.elapsed() < ttl).then(|| identity.clone())
    }

    fn put(&self, root: &str, identity: Option<Value>) {
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, (at, found)| {
                at.elapsed()
                    < if found.is_some() {
                        FOUND_TTL
                    } else {
                        MISSING_TTL
                    }
            });
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(root.to_owned(), (Instant::now(), identity));
    }
}

impl Orchestrator {
    /// The repository identity of `root`, from the cache or from its git remotes.
    async fn repository_identity(&self, root: &str) -> Option<Value> {
        if let Some(known) = self.inner.identities.get(root) {
            return known;
        }
        let identity = tokio::time::timeout(
            LOOKUP_TIMEOUT,
            t3_git::identity::resolve_repository_identity(Path::new(root)),
        )
        .await
        .ok()
        .flatten()
        .and_then(|identity| serde_json::to_value(identity).ok());
        self.inner.identities.put(root, identity.clone());
        identity
    }

    /// Fills in each project's `repositoryIdentity` (null when it has none).
    pub(crate) async fn enrich_projects(&self, projects: &mut [ProjectShell]) {
        let roots: Vec<String> = projects.iter().map(|p| p.workspace_root.clone()).collect();
        let found: Vec<Option<Value>> = stream::iter(roots)
            .map(|root| async move { self.repository_identity(&root).await })
            .buffered(CONCURRENCY)
            .collect()
            .await;
        for (project, identity) in projects.iter_mut().zip(found) {
            project.repository_identity = Some(identity);
        }
    }

    pub(crate) async fn enrich_project(&self, project: &mut ProjectShell) {
        self.enrich_projects(std::slice::from_mut(project)).await;
    }
}
